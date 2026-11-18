// Deselecting to nothing also drops the "All from spawn" pin (#938), so the
// lanes stop tinting a family the inspector no longer describes. Selecting a
// different task, span or event is not a deselect and keeps the pin.
//
// The store patches for the deselect paths live here; a lane click reports the
// same rule as `clearSpawnPin` from resolveLaneClick.

import type { SelectionSlice } from "../../types/state.js";

/** A click on empty lane or spans-track space: clear the whole selection. */
export const DESELECT_PATCH: Readonly<Partial<SelectionSlice>> = Object.freeze({
  selectedTaskId: null,
  spanFocus: null,
  focusedSpanId: null,
  pinnedEvent: null,
  pollDetail: null,
  taskDump: null,
  scopedSpawnLoc: null,
});

/** The status bar's clear: its existing field set, plus the pin. */
export const STATUS_CLEAR_PATCH: Readonly<Partial<SelectionSlice>> = Object.freeze({
  selectedTaskId: null,
  spanFocus: null,
  focusedSpanId: null,
  pinnedEvent: null,
  taskDump: null,
  scopedSpawnLoc: null,
});

/**
 * Escape's fallback once the cascade had nothing open: clear the task, span
 * focus and pin. Returns null when there is nothing to clear, so Escape does
 * not dispatch a no-op update.
 */
export function escapeDeselectPatch(
  sel: Readonly<SelectionSlice>,
): Partial<SelectionSlice> | null {
  if (
    sel.selectedTaskId === null &&
    sel.spanFocus === null &&
    sel.focusedSpanId === null &&
    sel.scopedSpawnLoc === null
  ) {
    return null;
  }
  return { selectedTaskId: null, spanFocus: null, focusedSpanId: null, scopedSpawnLoc: null };
}

/** Nothing stays selected once the task and any span focus are gone. */
function leavesNothingSelected(sel: Readonly<SelectionSlice>): boolean {
  return sel.selectedTaskId === null && sel.spanFocus === null && sel.focusedSpanId === null;
}

/**
 * Toggling a pinned custom event off. When nothing else is selected afterwards
 * that is a deselect, so the pin goes too; otherwise only the event clears.
 */
export function eventToggleOffPatch(sel: Readonly<SelectionSlice>): Partial<SelectionSlice> {
  return leavesNothingSelected(sel)
    ? { pinnedEvent: null, scopedSpawnLoc: null }
    : { pinnedEvent: null };
}

/**
 * The pin part of the inspector's Escape close. Closing a pinned event with no
 * task or span selected leaves nothing selected, the same deselect as
 * eventToggleOffPatch, so the pin goes too. Closing Poll Detail, a region or
 * the jump marker on its own keeps the pin.
 */
export function inspectorEscapePinPatch(sel: Readonly<SelectionSlice>): Partial<SelectionSlice> {
  return sel.pinnedEvent !== null && leavesNothingSelected(sel) ? { scopedSpawnLoc: null } : {};
}
