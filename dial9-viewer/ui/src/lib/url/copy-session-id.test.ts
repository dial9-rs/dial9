// The "Copy session ID" button (issue #832). The env is node (no DOM), so a
// minimal structural fake element stands in: the helper only uses
// createElement / appendChild / remove / addEventListener / textContent /
// title / style, which the fake models.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Dial9Session } from "../trace/session.js";
import { mountCopySessionId } from "./copy-session-id.js";

type Listener = () => void;

interface FakeEl {
  tagName: string;
  type: string;
  className: string;
  textContent: string;
  title: string;
  style: { cssText: string };
  children: FakeEl[];
  parent: FakeEl | null;
  listeners: Map<string, Listener[]>;
  ownerDocument: { createElement(tag: string): FakeEl };
  appendChild(child: FakeEl): void;
  remove(): void;
  addEventListener(type: string, fn: Listener): void;
  removeEventListener(type: string, fn: Listener): void;
  click(): void;
}

function makeEl(tag: string): FakeEl {
  const el: FakeEl = {
    tagName: tag.toUpperCase(),
    type: "",
    className: "",
    textContent: "",
    title: "",
    style: { cssText: "" },
    children: [],
    parent: null,
    listeners: new Map(),
    ownerDocument: { createElement: makeEl },
    appendChild(child) {
      child.parent = el;
      el.children.push(child);
    },
    remove() {
      if (el.parent) el.parent.children = el.parent.children.filter((c) => c !== el);
      el.parent = null;
    },
    addEventListener(type, fn) {
      el.listeners.set(type, [...(el.listeners.get(type) ?? []), fn]);
    },
    removeEventListener(type, fn) {
      el.listeners.set(type, (el.listeners.get(type) ?? []).filter((f) => f !== fn));
    },
    click() {
      for (const fn of el.listeners.get("click") ?? []) fn();
    },
  };
  return el;
}

const asHost = (el: FakeEl): HTMLElement => el as unknown as HTMLElement;
const SESSION = "123e4567-e89b-42d3-a456-426614174000";

describe("mountCopySessionId", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
    Dial9Session._setStorage(null);
    Dial9Session._setRandomUuid(null);
  });

  it("appends a labelled button that explains what the ID is for", () => {
    const host = makeEl("div");
    const handle = mountCopySessionId(asHost(host), { getId: () => SESSION });
    expect(host.children).toHaveLength(1);
    const btn = host.children[0]!;
    expect(handle.el).toBe(btn as unknown as HTMLButtonElement);
    expect(btn.tagName).toBe("BUTTON");
    expect(btn.type).toBe("button");
    expect(btn.textContent).toBe("Copy session ID");
    expect(btn.title).toMatch(/session ID/);
    expect(btn.title).toMatch(/report/i);
    expect(btn.title).toMatch(/no account, bucket or trace data/);
  });

  it("copies this tab's session ID and flashes, then restores the label", async () => {
    const host = makeEl("div");
    const copy = vi.fn(async (_text: string) => {});
    mountCopySessionId(asHost(host), { getId: () => SESSION, copy, feedbackMs: 500 });
    const btn = host.children[0]!;
    btn.click();
    await vi.advanceTimersByTimeAsync(0);
    expect(copy).toHaveBeenCalledWith(SESSION);
    expect(btn.textContent).toBe("Copied");
    await vi.advanceTimersByTimeAsync(500);
    expect(btn.textContent).toBe("Copy session ID");
  });

  it("defaults to the same ID session.js attaches to /api requests", async () => {
    const store = new Map<string, string>();
    Dial9Session._setStorage({
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => void store.set(k, v),
    });
    Dial9Session._setRandomUuid(() => SESSION);
    // A request has already carried the ID; a fresh one must not be minted.
    const sent = Dial9Session.headers()["x-dial9-session-id"];
    Dial9Session._setRandomUuid(() => "987e6543-e21b-42d3-a456-426614174999");
    const host = makeEl("div");
    const copy = vi.fn(async (_text: string) => {});
    mountCopySessionId(asHost(host), { copy });
    host.children[0]!.click();
    await vi.advanceTimersByTimeAsync(0);
    expect(sent).toBe(SESSION);
    expect(copy).toHaveBeenCalledWith(SESSION);
  });

  it("says so instead of copying when no session ID can be made", async () => {
    const host = makeEl("div");
    const copy = vi.fn(async (_text: string) => {});
    mountCopySessionId(asHost(host), { getId: () => null, copy });
    const btn = host.children[0]!;
    btn.click();
    await vi.advanceTimersByTimeAsync(0);
    expect(copy).not.toHaveBeenCalled();
    expect(btn.textContent).toBe("No session ID");
  });

  it("reports a failed clipboard write and offers the ID to copy by hand", async () => {
    const host = makeEl("div");
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const showForManualCopy = vi.fn((_id: string) => {});
    mountCopySessionId(asHost(host), {
      getId: () => SESSION,
      copy: async () => {
        throw new Error("denied");
      },
      showForManualCopy,
    });
    const btn = host.children[0]!;
    btn.click();
    await vi.advanceTimersByTimeAsync(0);
    expect(btn.textContent).toBe("Copy failed");
    expect(showForManualCopy).toHaveBeenCalledWith(SESSION);
    expect(warn).toHaveBeenCalled();
    warn.mockRestore();
  });

  it("pushes itself to the container's right edge only when asked", () => {
    const plain = makeEl("div");
    mountCopySessionId(asHost(plain), { getId: () => SESSION });
    expect(plain.children[0]!.style.cssText).not.toMatch(/margin-left:auto/);
    const pushed = makeEl("div");
    mountCopySessionId(asHost(pushed), { getId: () => SESSION, pushRight: true });
    expect(pushed.children[0]!.style.cssText).toMatch(/margin-left:auto/);
  });

  it("dispose detaches the button and its listener", () => {
    const host = makeEl("div");
    const handle = mountCopySessionId(asHost(host), { getId: () => SESSION });
    const btn = host.children[0]!;
    handle.dispose();
    expect(host.children).toHaveLength(0);
    expect(btn.listeners.get("click")).toEqual([]);
  });
});
