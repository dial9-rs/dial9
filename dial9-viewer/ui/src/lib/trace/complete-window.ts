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
 *  every worker's events are present. No window means the load is complete. */
export function inCompleteWindow(
  completeWindow: CompleteWindow | null | undefined,
  readyTs: number,
  pollStart: number,
): boolean {
  return (
    completeWindow == null ||
    (readyTs >= completeWindow.start && pollStart <= completeWindow.end)
  );
}
