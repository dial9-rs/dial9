// Where readiness-to-poll pairings may be inferred.
//
// A file sealed mid-write leaves each thread's still-buffered events to the
// next file, so near the edges of a load some workers' streams have stopped
// while others run on (trace_parser.js deriveCompleteWindow). There, the wake,
// spawn or poll that would contradict a pairing can be in a file that is not
// loaded. The frozen core (trace_analysis.js) keeps its own copy of this test.

import type { CompleteWindow } from "../../types/trace.js";

export type { CompleteWindow };

/** Whether readiness at `readyTs` explaining a poll at `pollStart` lies where
 *  every worker's events are present, and on one side of every cut poll's end
 *  (`cutPollEnds`: a poll whose start is not loaded ended there, and readiness
 *  at or before it may have landed inside it). No window means the load is
 *  complete. */
export function inCompleteWindow(
  completeWindow: CompleteWindow | null | undefined,
  readyTs: number,
  pollStart: number,
): boolean {
  if (completeWindow == null) return true;
  if (readyTs < completeWindow.start || pollStart > completeWindow.end) return false;
  const cuts = completeWindow.cutPollEnds;
  if (cuts && cuts.length > 0) {
    let lo = 0, hi = cuts.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (cuts[mid]! < readyTs) lo = mid + 1;
      else hi = mid;
    }
    if (lo < cuts.length && cuts[lo]! < pollStart) return false;
  }
  return true;
}
