// A failed send's line stands while the session's view is open and goes when the view closes, so
// a reopen of the same store shows none.

import { describe, expect, it } from "vitest";

import { ManualClock } from "#renderer/lib/clock.js";
import {
  offScreenRowLimit,
  openingPageLimit,
  readsNothing,
} from "#test/helpers/session/store/fixtures.js";
import { SessionStoreRegistry } from "./registry.js";

const SESSION_ID = "session-1";
const AT = "2026-01-01T00:00:00.000Z";
const NOT_CONNECTED = "Send failed · Not connected";
const NOT_CONNECTED_FAILURE = { label: NOT_CONNECTED, failedAt: AT, afterEventId: undefined };

describe("SentMessages: a failed send's line lasts while the session's view is open", () => {
  it("drops the line when the view closes, and a send failing while closed leaves none", () => {
    const registry = new SessionStoreRegistry({
      openingPageLimit,
      offScreenRowLimit,
      read: readsNothing,
      clock: new ManualClock(0),
    });
    const { sentMessages } = registry.open(SESSION_ID);
    const endView = registry.markOnScreen(SESSION_ID);
    sentMessages.press({ key: "send-1", content: "Run the tests", sentAt: AT });
    sentMessages.fail({ key: "send-1", ...NOT_CONNECTED_FAILURE });
    expect(sentMessages.snapshot()).toStrictEqual([
      { kind: "failed", key: "send-1", ...NOT_CONNECTED_FAILURE },
    ]);
    sentMessages.press({ key: "send-2", content: "Then the linter", sentAt: AT });

    endView();
    // The line goes with the view; a send still on its way stays.
    expect(sentMessages.snapshot()).toStrictEqual([
      { kind: "sent", key: "send-2", content: "Then the linter", sentAt: AT },
    ]);
    sentMessages.fail({ key: "send-2", ...NOT_CONNECTED_FAILURE });

    const endReturn = registry.markOnScreen(SESSION_ID);
    expect(registry.peek(SESSION_ID)?.sentMessages).toBe(sentMessages);
    expect(sentMessages.snapshot()).toStrictEqual([]);
    endReturn();
    registry.disposeAll();
  });
});
