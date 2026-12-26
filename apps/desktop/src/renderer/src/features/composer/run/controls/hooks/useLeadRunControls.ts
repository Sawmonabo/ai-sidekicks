// The composer's run controls: the one dispatcher pause or resume and interrupt for the lead's live
// run go through, which the palette's rows share, and the interrupt a waiting message's `Send now`
// makes through it. The lead's run is read from the session store when `Send now` is pressed, never
// subscribed to, so an event the store takes re-renders no part of the composer through this. A
// child's controls are reached in its own view, never from the composer.

import { useCallback, useMemo } from "react";

import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { selectPartition } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { readComposerTarget } from "#renderer/features/composer/target.js";
import { settleRunControl } from "../contributions/commands.js";
import { leadRunOf } from "../lead-run.js";
import type { RunControlCalls } from "../services/dispatch.js";
import { useRunControlDispatch, type RunControlDispatchState } from "./useRunControlDispatch.js";

/** The lead's run controls: the dispatcher the palette's rows share, and `Send now`. */
export interface LeadRunControls {
  /** The one dispatcher and its in-flight latch, which the palette's rows dispatch through. */
  readonly dispatchState: RunControlDispatchState;
  /**
   * Interrupts the lead's turn and delivers the waiting item first. Rejects with the daemon's
   * refusal, or when the lead has no live run to interrupt.
   */
  readonly sendNow: (queueItemId: string) => Promise<void>;
}

/** Hold the lead's run controls for the caller's session. */
export function useLeadRunControls(
  bridge: PlatformBridge,
  sessionStore: SessionStore,
): LeadRunControls {
  const directory = useSessionDirectory(sessionDirectoryFeedFor(bridge));
  const exchangeEventId = listedSessionOf(directory, sessionStore.sessionId)?.exchange
    ?.latestEventId;
  const calls = useMemo(
    () => runControlCallsOver(bridge, exchangeEventId),
    [bridge, exchangeEventId],
  );
  const dispatchState = useRunControlDispatch(bridge, calls);
  const sendNow = useCallback(
    async (queueItemId: string) => {
      const run = leadRunOf(
        readComposerTarget(sessionStore),
        selectPartition(sessionStore.snapshot(), "run"),
      );
      if (run === undefined) {
        throw new Error("The lead has no live run for a waiting message to be sent ahead of");
      }
      const target = {
        runId: run.runId,
        expectedRunVersion: dispatchState.dispatcher.comparandFor(run.runId, run.runVersion),
      };
      const admission = dispatchState.dispatch({ runId: run.runId }, "interrupt", (dispatcher) =>
        dispatcher.interrupt(target, { deliverFirst: queueItemId }),
      );
      await settleRunControl(admission, "interrupt", queueItemId);
    },
    [sessionStore, dispatchState],
  );
  return useMemo(() => ({ dispatchState, sendNow }), [dispatchState, sendNow]);
}

/** The four control calls over the daemon; a refused call rejects with the daemon's refusal. */
export function runControlCallsOver(
  bridge: PlatformBridge,
  exchangeEventId?: string,
): RunControlCalls {
  return {
    pause: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "agent.run.pause", request)),
    resume: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "agent.run.resume", request)),
    intervene: async (request) => {
      const target =
        exchangeEventId !== undefined &&
        request.type === "interrupt" &&
        request.pending === "nextTurn" &&
        request.deliverFirst === undefined
          ? { ...request, exchangeEventId }
          : request;
      return unwrapDaemonReply(await callDaemon(bridge, "agent.run.intervene", target));
    },
    childSteer: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "agent.childRun.steer", request)),
  };
}
