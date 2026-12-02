// Issue #938: deselecting to nothing must also clear the "All from spawn" pin,
// or the lanes keep tinting a family the inspector no longer describes.

import { describe, it, expect } from "vitest";
import { createViewerStore } from "./store.js";
import {
  DESELECT_PATCH,
  STATUS_CLEAR_PATCH,
  escapeDeselectPatch,
  eventToggleOffPatch,
  inspectorEscapePinPatch,
} from "./deselect.js";
import type { SelectionSlice } from "../../types/state.js";

const PIN = "src/main.rs:418:25";

function selection(over: Partial<SelectionSlice>): SelectionSlice {
  const store = createViewerStore({ scheduler: () => {} });
  store.update("selection", over);
  return store.getState().selection;
}

describe("deselect patches clear the spawn pin", () => {
  it("empty-space clicks and the status-bar clear drop a pinned family", () => {
    for (const patch of [DESELECT_PATCH, STATUS_CLEAR_PATCH]) {
      const store = createViewerStore({ scheduler: () => {} });
      store.update("selection", { selectedTaskId: 0x1a, scopedSpawnLoc: PIN });
      store.update("selection", patch);
      const sel = store.getState().selection;
      expect(sel.selectedTaskId).toBeNull();
      expect(sel.scopedSpawnLoc).toBeNull();
    }
  });

  it("the status-bar clear keeps its old field set (Poll Detail stays)", () => {
    expect("pollDetail" in STATUS_CLEAR_PATCH).toBe(false);
  });
});

describe("escapeDeselectPatch", () => {
  it("clears the task and the pin together", () => {
    const patch = escapeDeselectPatch(selection({ selectedTaskId: 0x1a, scopedSpawnLoc: PIN }));
    expect(patch).toMatchObject({ selectedTaskId: null, scopedSpawnLoc: null });
  });

  it("clears a pin held with nothing selected", () => {
    expect(escapeDeselectPatch(selection({ scopedSpawnLoc: PIN }))).toMatchObject({
      scopedSpawnLoc: null,
    });
  });

  it("is a no-op when nothing is selected or pinned", () => {
    expect(escapeDeselectPatch(selection({}))).toBeNull();
  });
});

describe("eventToggleOffPatch", () => {
  it("drops the pin when toggling the event off leaves nothing selected", () => {
    expect(eventToggleOffPatch(selection({ scopedSpawnLoc: PIN }))).toEqual({
      pinnedEvent: null,
      scopedSpawnLoc: null,
    });
  });

  it("keeps the pin while a task is still selected", () => {
    expect(eventToggleOffPatch(selection({ selectedTaskId: 7, scopedSpawnLoc: PIN }))).toEqual({
      pinnedEvent: null,
    });
  });
});

describe("inspectorEscapePinPatch", () => {
  const event = { name: "db.query" } as unknown as SelectionSlice["pinnedEvent"];

  it("drops the pin when Escape closes an event and nothing else is selected", () => {
    expect(
      inspectorEscapePinPatch(selection({ pinnedEvent: event, scopedSpawnLoc: PIN })),
    ).toEqual({ scopedSpawnLoc: null });
  });

  it("keeps the pin while a task is still selected", () => {
    expect(
      inspectorEscapePinPatch(
        selection({ pinnedEvent: event, selectedTaskId: 7, scopedSpawnLoc: PIN }),
      ),
    ).toEqual({});
  });

  it("keeps the pin when Escape closes something other than an event", () => {
    expect(inspectorEscapePinPatch(selection({ scopedSpawnLoc: PIN }))).toEqual({});
  });
});
