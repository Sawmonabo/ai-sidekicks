// The context used when mounting a transcript pane in a test.

import { createFixtureBridge } from "#renderer/services/platform/bridge.fixture.js";
import { paneContext } from "#test/helpers/pane-context.js";
import { EMPTY_SESSION_SCENARIO } from "#fixtures/scenarios/empty-session.js";
import { WindowStore } from "#renderer/store/window/store.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { TranscriptPaneContext } from "./TranscriptPane.js";

/** The session id the pane suite's route and store share. */
const TRANSCRIPT_PANE_SESSION_ID = "session-transcript";

/**
 * The transcript pane's context over the shared builder. The window store opens on the session's
 * route, because the pane subscribes to it for its breadcrumb address.
 */
export function transcriptPaneContext(
  sessionStore: SessionStore,
  sessionId: string = TRANSCRIPT_PANE_SESSION_ID,
): TranscriptPaneContext {
  return paneContext(
    { kind: "transcript" },
    {
      paneId: "transcript-pane",
      bridge: createFixtureBridge({ scenario: EMPTY_SESSION_SCENARIO }).bridge,
      sessionStore,
      frameStore: new WindowStore({ initialRoute: { kind: "session", sessionId } }),
    },
  );
}
