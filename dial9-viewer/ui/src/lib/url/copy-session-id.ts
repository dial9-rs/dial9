// A button that copies the session ID (session.js) this page sends with its
// /api requests, so a user reporting a problem can quote it: the server logs it
// as `session_id` (issue #832). The ID lives in sessionStorage, so tabs opened
// from this one share it. The page provides the mount point; this module owns
// the element, its inline look, and the copy mechanics.

import { Dial9Session } from "../trace/session.js";
import { copyText, type CopyLinkHandle } from "./copy-link.js";

export interface CopySessionIdOptions {
  /** Session ID supplier; defaults to this tab's `Dial9Session.get()`. */
  getId?: () => string | null;
  /** Clipboard write; injectable for tests. */
  copy?: (text: string) => Promise<void>;
  /** Shows the ID for a manual copy when the clipboard write fails. */
  showForManualCopy?: (id: string) => void;
  /** Feedback flash duration, ms. */
  feedbackMs?: number;
  /** Push the button to the container's right edge (`margin-left:auto`). */
  pushRight?: boolean;
}

const LABEL = "Copy session ID";

function promptForManualCopy(id: string): void {
  window.prompt("Copy this session ID:", id);
}

/** Mount the copy-session-ID button into `container` (appended last). */
export function mountCopySessionId(
  container: HTMLElement,
  options: CopySessionIdOptions = {},
): CopyLinkHandle {
  const btn = container.ownerDocument.createElement("button");
  btn.type = "button";
  btn.className = "d9-copy-session-id";
  btn.textContent = LABEL;
  btn.title =
    "Copy the session ID this page sends with its server requests. Include " +
    "it when reporting a problem so those requests can be found in the " +
    "server logs. It holds no account, bucket or trace data.";
  // Same look as the copy-link button, so the two read as a pair; spacing
  // comes from the container's flex gap.
  btn.style.cssText =
    (options.pushRight === true ? "margin-left:auto;" : "") +
    "padding:2px 8px;font:inherit;color:#e0e0e0;" +
    "background:#0f3460;border:1px solid #533483;border-radius:4px;" +
    "cursor:pointer;flex-shrink:0;";

  let feedbackTimer: ReturnType<typeof setTimeout> | null = null;
  function flash(label: string): void {
    btn.textContent = label;
    if (feedbackTimer !== null) clearTimeout(feedbackTimer);
    feedbackTimer = setTimeout(() => {
      feedbackTimer = null;
      btn.textContent = LABEL;
    }, options.feedbackMs ?? 1200);
  }

  const onClick = (): void => {
    const id = options.getId !== undefined ? options.getId() : Dial9Session.get();
    if (id === null) {
      flash("No session ID");
      return;
    }
    (options.copy ?? copyText)(id).then(
      () => flash("Copied"),
      (err: unknown) => {
        console.warn("copy-session-id: clipboard write failed:", err);
        flash("Copy failed");
        // Unlike a link, the ID is shown nowhere else, so offer it to copy
        // by hand.
        (options.showForManualCopy ?? promptForManualCopy)(id);
      },
    );
  };
  btn.addEventListener("click", onClick);
  container.appendChild(btn);

  return {
    el: btn,
    dispose() {
      btn.removeEventListener("click", onClick);
      if (feedbackTimer !== null) clearTimeout(feedbackTimer);
      btn.remove();
    },
  };
}
