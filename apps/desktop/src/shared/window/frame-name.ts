// A window's id is the frame name the hidden console document opens it under with `window.open`;
// main reads the name back to build the window and find it again, and the renderer keys the
// window's kept layout by it. A window of session views is `window/<key>`; a pane in a window of
// its own is `pane/<pane kind>/<session id>`. Both sides compose and parse the console window's
// name here.

/** The identifier characters every part of a frame name is drawn from. */
export const FRAME_NAME_IDENTIFIER = "[A-Za-z0-9_-]{1,128}";

/** A saved pane can finish opening after focus has moved to another app. */
export const INACTIVE_PANE_FEATURE = "inactive=1";

const CONSOLE_WINDOW_ID = new RegExp(`^window/${FRAME_NAME_IDENTIFIER}$`);

/** The id of a new window of session views, from a fresh `key` (a UUID). */
export function consoleWindowId(key: string): string {
  return `window/${key}`;
}

/** Whether `value` is the id of a window of session views. */
export function isConsoleWindowId(value: unknown): value is string {
  return typeof value === "string" && CONSOLE_WINDOW_ID.test(value);
}

const PANE_WINDOW_ID = new RegExp(`^pane/(${FRAME_NAME_IDENTIFIER})/(${FRAME_NAME_IDENTIFIER})$`);

/** A pane's unique native window across all views of its session. */
export function paneWindowId(kind: string, sessionId: string): string {
  return `pane/${kind}/${sessionId}`;
}

/** Read the kind and session named by a pane's window. */
export function paneWindowSubject(name: string): { kind: string; sessionId: string } | undefined {
  const match = PANE_WINDOW_ID.exec(name);
  const kind = match?.[1];
  const sessionId = match?.[2];
  return kind && sessionId ? { kind, sessionId } : undefined;
}

/** A new view under the pointer opens without taking capture away from the origin window. */
export function tornOffWindowId(key: string): string {
  return consoleWindowId(`drag-${key}`);
}

/** Whether a newly created window should leave focus on the pointer's current owner. */
export function isTornOffWindow(id: string): boolean {
  return id.startsWith(tornOffWindowId(""));
}
