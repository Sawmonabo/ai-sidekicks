import { useCallback, useLayoutEffect, useMemo, useState } from "react";

import type { QueueItemId } from "@ai-sidekicks/contracts/run/queue";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { useSessionPartition } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { childActivityWords, runFailureWords } from "#renderer/lib/child-run-words.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { codeWords, refusalCause } from "#renderer/lib/code-words.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { ChildConversationProps } from "#renderer/registries/transcript/child.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { WorkingLine } from "../../components/WorkingLine.js";
import { PendingApprovals } from "../../approval/components/PendingApprovals.js";
import { focusChildBackground } from "../../background-requests.js";
import { useCanMoveHelpers } from "../../hooks/useMoveToBackground.js";
import { steerDraftKey } from "../../draft-line/draft-key.js";
import { ComposerHeldDraft } from "../../held-draft/holder.js";
import { useServeComposerRequests } from "../../hooks/useServeComposerRequests.js";
import { offeredRunControls, type PaletteRunControl } from "../../run/controls/gating.js";
import { runControlCallsOver } from "../../run/controls/hooks/useLeadRunControls.js";
import { useInterruptKeybinding } from "../../run/controls/hooks/useInterruptKeybinding.js";
import { useRunControlDispatch } from "../../run/controls/hooks/useRunControlDispatch.js";
import { SteerBox } from "./SteerBox.js";

/** The child's working line. A helper is addressed through its parent, a separate run directly. */
export function ChildControls(props: ChildConversationProps): React.JSX.Element {
  const { child, sessionStore, isFocused } = props;
  const { bridge, draftStore } = props.context;
  const { sessionId } = sessionStore;
  const body = useSessionPartition(sessionStore, "run")[child.childRunId]?.body;
  const clock = useClock();
  const calls = useMemo(() => runControlCallsOver(bridge), [bridge]);
  const { dispatcher, dispatch } = useRunControlDispatch(bridge, calls);
  const [failure, setFailure] = useState<string>();
  const [lostHold, setLostHold] = useState(false);
  const canMoveHelpers = useCanMoveHelpers(bridge, sessionId, child.head.providerName);
  useLayoutEffect(() => {
    if (!isFocused) return undefined;
    return focusChildBackground(child, canMoveHelpers, (target) => {
      setFailure(undefined);
      void callDaemon(bridge, "agent.command.background", {
        sessionId: heldIdAsWireId<SessionId>(sessionId),
        target,
      }).then((reply) => {
        if (reply.status === "refused" && reply.refusal.code !== "agent.command.notInForeground") {
          const { code, detail } = reply.refusal;
          setFailure("Couldn't move to background · " + refusalCause(code, undefined, detail));
        }
      });
    });
  }, [child, sessionId, bridge, isFocused, canMoveHelpers]);
  const control = useCallback(
    async (act: PaletteRunControl, deliverFirst?: string): Promise<void> => {
      const runId = child.kind === "run" ? child.childRunId : child.runId;
      const expectedRunVersion = dispatcher.comparandFor(runId, child.runVersion);
      const admitted = dispatch({ runId }, act, async (current) => {
        setLostHold(false);
        if (child.kind === "run") {
          const target = { runId, expectedRunVersion };
          if (act === "interrupt") {
            return await current.interrupt(
              target,
              deliverFirst === undefined ? {} : { deliverFirst },
            );
          }
          return await current[act](target);
        }
        const subject = { targetRunId: runId, childHandle: child.childHandle, expectedRunVersion };
        if (act === "interrupt") {
          unwrapDaemonReply(
            await callDaemon(bridge, "agent.childRun.interrupt", {
              ...subject,
              clientIdempotencyKey: crypto.randomUUID(),
              ...(deliverFirst === undefined
                ? {}
                : { deliverFirst: heldIdAsWireId<QueueItemId>(deliverFirst) }),
            }),
          );
        } else {
          const result = unwrapDaemonReply(
            await callDaemon(bridge, "agent.childRun.paused.update", {
              ...subject,
              paused: act === "pause",
            }),
          );
          setLostHold(result.holdLost === true);
        }
        return undefined;
      });
      if (admitted.admitted) await admitted.settled;
    },
    [child, dispatch, bridge, dispatcher],
  );
  const draftKey = steerDraftKey(sessionId, child.childHandle);
  const heldDraft = useMemo(
    () => new ComposerHeldDraft({ draftKey, draftStore }),
    [draftKey, draftStore],
  );
  const editing = useServeComposerRequests(
    sessionStore,
    draftStore,
    heldDraft,
    (queueItemId) => control("interrupt", queueItemId),
    undefined,
    undefined,
    draftKey,
  );
  const press = (act: PaletteRunControl) => {
    setFailure(undefined);
    void control(act).catch((error: unknown) => {
      const refusal = coerceToRefusal(error, "child-control");
      setFailure(
        codeWords(act) + " failed · " + refusalCause(refusal.code, undefined, refusal.detail),
      );
    });
  };
  useInterruptKeybinding(
    "child",
    isFocused && offeredRunControls(child.state).includes("interrupt")
      ? () => press("interrupt")
      : undefined,
  );
  const paused = child.state === "paused" || child.state === "pausing";
  const cause = runFailureWords(child.head.failureReason?.failureCause, useClockLocale());
  const status =
    child.state === "running"
      ? (childActivityWords(child.head.activity) ?? "Thinking")
      : child.state === "failed" && cause !== undefined
        ? "Failed · " + cause
        : child.state === "waitingForApproval"
          ? "Waiting for approval"
          : child.state === "waitingForInput"
            ? "Waiting on you"
            : codeWords(child.state);
  return (
    <footer className="meridian-run-composer__foot">
      <WorkingLine
        key={child.childRunId}
        bridge={bridge}
        sessionId={sessionId}
        state={child.state}
        runId={child.childRunId}
        isChild
        activity={status}
        startedAt={child.head.startedAt}
        stoppedAt={child.head.endedAt ?? readWireString(body?.["stateChangedAt"])}
      >
        {offeredRunControls(child.state).map((act) =>
          act === "interrupt" ? (
            <button key={act} type="button" onClick={() => press(act)}>
              Interrupt
            </button>
          ) : (
            <button key="pause" type="button" aria-pressed={paused} onClick={() => press(act)}>
              Pause
            </button>
          ),
        )}
      </WorkingLine>
      {failure === undefined && !lostHold ? null : (
        <div className="meridian-run-composer__failure">
          {failure ?? "Couldn't resume · the pause was lost"}
        </div>
      )}
      <PendingApprovals runId={child.childRunId} />
      {!child.head.canSteer ? null : (
        <SteerBox
          sessionStore={sessionStore}
          clock={clock}
          childHandle={child.childHandle}
          agent={child.kind === "run" ? { id: child.agentId, bridge } : undefined}
          agentName={child.head.agentName}
          dispatcher={dispatcher}
          draftStore={draftStore}
          editor={editing?.draftStore}
        />
      )}
    </footer>
  );
}
