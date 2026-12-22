// A session's tool servers while the caller is mounted: `undefined` until the first list arrives,
// then the newest list, or `lost` when the daemon's list could not be read, which a read-again
// follows afresh. A refused list is read again by itself first, and the retries count on across a
// read-again until a list arrives, so a press once they are spent does not start them over; a lost
// list is also read again when the window regains focus.

import { useCallback, useEffect, useState } from "react";

import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import type { Clock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { RefreshScheduler } from "#renderer/lib/reads/refresh/scheduler.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import {
  NO_TRIGGERING_EVENT_KINDS,
  requestReadOnWindowFocus,
} from "#renderer/store/reads/triggers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import {
  followSessionMcpServers,
  type SessionMcpServerFrame,
} from "#renderer/services/daemon/session-mcp-servers.js";

/** The newest frame, and the act that follows the list afresh after it was lost. */
export interface SessionMcpServersReading {
  readonly frame: SessionMcpServerFrame | undefined;
  readonly readAgain: () => void;
}

/** Follow `sessionId`'s tool servers while mounted; `clock` times the retries' waits. */
export function useSessionMcpServers(
  bridge: PlatformBridge,
  sessionId: SessionId,
  clock: Clock,
): SessionMcpServersReading {
  // Bumped by a read-again, so the effect closes the lost stream and opens a fresh one.
  const [readCount, setReadCount] = useState(0);
  // One count per session's list, held in state so a read-again keeps it; another session, bridge
  // or clock replaces it while rendering, so the follow below never opens on a stale one.
  const [heldRetries, setHeldRetries] = useState(() => ({
    bridge,
    sessionId,
    clock,
    retries: new ReadRetries(clock),
  }));
  let retries = heldRetries.retries;
  if (
    heldRetries.bridge !== bridge ||
    heldRetries.sessionId !== sessionId ||
    heldRetries.clock !== clock
  ) {
    retries = new ReadRetries(clock);
    setHeldRetries({ bridge, sessionId, clock, retries });
  }
  const { value: frame, publish: setFrame } = useSubjectScopedState<
    SessionMcpServerFrame | undefined
  >(retries, String(readCount), () => undefined);
  useEffect(
    () => followSessionMcpServers(bridge, sessionId, retries, clock, setFrame),
    [bridge, sessionId, retries, clock, setFrame],
  );
  const readAgain = useCallback(() => {
    setReadCount((count) => count + 1);
  }, []);
  // The window's return reads a lost list again, as a press does; a listed one is already live.
  const isLost = frame?.kind === "lost";
  const ownerWindow = useOwnerWindow();
  useEffect(() => {
    if (!isLost) {
      return undefined;
    }
    const triggeredReads = new RefreshScheduler({
      clock,
      perform: () => {
        readAgain();
        return Promise.resolve();
      },
    });
    const detach = requestReadOnWindowFocus(
      {
        triggeringEventKinds: NO_TRIGGERING_EVENT_KINDS,
        requestRead: (reason) => {
          triggeredReads.request(reason);
        },
      },
      ownerWindow,
    );
    return () => {
      detach();
      triggeredReads.dispose();
    };
  }, [isLost, clock, ownerWindow, readAgain]);
  return { frame, readAgain };
}
