import { useEffect, useMemo, useState } from "react";
import type { GitBranchContextReadResponse } from "@ai-sidekicks/contracts/git/local";
import type { WorkingTreeChange } from "@ai-sidekicks/contracts/repo/git-reads";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { watchWorkingFolder } from "../workspace.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useSessionReadTriggers } from "#renderer/store/reads/hooks/useSessionReadTriggers.js";
import {
  useWindowTriggeredRead,
  type WindowTriggeredReadHold,
} from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import type { ReadTriggerTarget } from "#renderer/store/reads/triggers.js";
import type { RestoredReview } from "#renderer/store/window/store.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** Either a tree change or an approval that may change the tree after this comparison. */
export type ReviewChange = WorkingTreeChange | symbol;

/** Refresh the branch from checkout and session events without replacing the displayed diff. */
export function useBranchContext(
  bridge: PlatformBridge,
  session: SessionStore,
  sessionId: SessionId,
  enabled: boolean,
  takeContext?: RestoredReview["takeContext"],
): WindowTriggeredReadHold<GitBranchContextReadResponse> & {
  readonly change: ReviewChange | undefined;
  readonly mode: WorkingTreeChange["mode"] | undefined;
} {
  const [change, setChange] = useState<ReviewChange>();
  const [mode, setMode] = useState<WorkingTreeChange["mode"]>();
  const clock = useClock();
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    session,
    enabled ? sessionId : undefined,
    () =>
      !enabled
        ? undefined
        : new PushDrivenRead<GitBranchContextReadResponse>({
            clock,
            origin: "git-status",
            read: async (signal, reasons) => {
              const saved = reasons.includes("subscribe")
                ? takeContext?.(bridge.transportReconnect.connection, sessionId)
                : undefined;
              return (
                saved ??
                unwrapDaemonReply(
                  await callDaemon(bridge, "git.branchContext.read", { sessionId }, { signal }),
                )
              );
            },
            shouldRetryFailedReads: true,
            subscribe: () => () => undefined,
          }),
  );
  useEffect(
    () =>
      subscribeToSessionEventKinds(session, ["approval.approved"], () =>
        setChange(Symbol("approval")),
      ),
    [session],
  );
  useEffect(
    () =>
      watchWorkingFolder(
        bridge,
        session,
        sessionId,
        clock,
        (frame) => {
          if (frame !== undefined) setChange(frame);
          read?.refresh(frame === undefined ? "reconnect" : "terminal-event");
        },
        setMode,
      ),
    [bridge, session, sessionId, clock, read],
  );
  const triggers = useMemo<ReadTriggerTarget>(
    () => ({
      triggeringEventKinds: new Set(["git.settled"]),
      requestRead: (reason) => read?.refresh(reason),
    }),
    [read],
  );
  useSessionReadTriggers(triggers, session);
  return { read, state, change, mode };
}
