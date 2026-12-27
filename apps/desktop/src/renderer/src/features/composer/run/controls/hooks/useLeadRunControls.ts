// The composer's run controls: the one dispatcher pause or resume and interrupt for the lead's live
// run go through, which the palette's rows share, and the interrupt a waiting message's `Send now`
// makes through it. The lead's run is read from the session store when `Send now` is pressed, never
// subscribed to, so an event the store takes re-renders no part of the composer through this. A
// child's controls are reached in its own view, never from the composer.

import { useCallback, useMemo } from "react";

import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { returnedDraft } from "#renderer/services/daemon/session/restore.js";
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
import { unfinishedPrompt } from "../services/unsend.js";
import type { RunControlCalls } from "../services/dispatch.js";
import { useRunControlDispatch, type RunControlDispatchState } from "./useRunControlDispatch.js";

/** The lead's run controls: the dispatcher the palette's rows share, and `Send now`. */
export interface LeadRunControls {
  /** Words shown during Stop, separate from the person's saved, editable line. */
  readonly returning: string | undefined;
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
  const { value: returning, publish } = useSubjectScopedState<{ words: string } | undefined>(
    sessionStore,
    sessionStore.sessionId,
    () => undefined,
  );
  const calls = useMemo((): RunControlCalls => {
    const controls = runControlCallsOver(bridge, exchangeEventId);
    return {
      ...controls,
      intervene: async (request) => {
        if (
          request.type !== "interrupt" ||
          request.pending !== "nextTurn" ||
          request.deliverFirst !== undefined ||
          request.reason !== undefined ||
          exchangeEventId !== undefined ||
          request.exchangeEventId !== undefined
        ) {
          return await controls.intervene(request);
        }
        const preview = unfinishedPrompt(sessionStore.snapshot(), request.targetRunId);
        if (preview) publish(preview);
        try {
          const response = await controls.intervene(request);
          if (response.state === "applied" && response.unsent) {
            const { message, files } = response.unsent;
            void sessionStore.composerRequests.returnToDraft(
              returnedDraft({ draft: [message], draftFiles: files }),
            );
          }
          return response;
        } finally {
          if (preview) publish((current) => (current === preview ? undefined : current));
        }
      },
    };
  }, [bridge, exchangeEventId, publish, sessionStore]);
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
  return useMemo(
    () => ({ dispatchState, sendNow, returning: returning?.words }),
    [dispatchState, sendNow, returning],
  );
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
