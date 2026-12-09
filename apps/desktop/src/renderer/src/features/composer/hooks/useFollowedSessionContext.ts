// One session's context reading, followed from the daemon for as long as the composer is mounted:
// one follow per session, released when the composer unmounts or moves to another session.

import { useEffect } from "react";

import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { followSessionContextReading } from "#renderer/services/daemon/session/context-reading.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { FollowedSessionContext } from "../followed-session-context.js";

/**
 * The holder of `sessionId`'s context reading, fed by the daemon's stream while mounted. A
 * session id the wire would not take follows nothing, and the holder stays without a reading.
 */
export function useFollowedSessionContext(
  bridge: PlatformBridge,
  sessionId: string,
): FollowedSessionContext {
  // One holder per session, so a reading of the session left behind never stands for the next
  // one. It owns no stream, so one a discarded render made needs no closing.
  const { value: sessionContext } = useSubjectScopedState(
    bridge,
    sessionId,
    () => new FollowedSessionContext(),
  );
  useEffect(() => {
    const wireSessionId = readSessionId(sessionId);
    if (wireSessionId === undefined) {
      return undefined;
    }
    return followSessionContextReading(bridge, wireSessionId, sessionContext.take);
  }, [bridge, sessionId, sessionContext]);
  return sessionContext;
}
