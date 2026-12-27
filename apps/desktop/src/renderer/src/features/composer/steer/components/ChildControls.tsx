import { useCallback, useContext, useLayoutEffect, useMemo } from "react";

import type { QueueItemId } from "@ai-sidekicks/contracts/run/queue";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { RunningCommandsContext } from "#renderer/store/session/commands.js";
import { ProviderSectionsContext } from "#renderer/store/providers/hooks/useProviderSections.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { useSessionPartition } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { childActivityWords, runFailureWords } from "#renderer/lib/child-run-words.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { ChildConversationProps } from "#renderer/registries/transcript/child.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { WorkingLine } from "../../components/WorkingLine.js";
import { GoalEditorDialog } from "../../command-list/components/GoalEditorDialog.js";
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
import { useRunControlFeedback } from "../../run/controls/hooks/useRunControlFeedback.js";
import { settleRunControl } from "../../run/controls/contributions/commands.js";
import { checkPauseOutcome } from "../../run/controls/services/dispatch.js";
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
  const controls = offeredRunControls(child.state);
  const { failure, beginFeedback } = useRunControlFeedback(
    sessionStore,
    controls.length > 0 ? child.childRunId : undefined,
  );
  const canMoveHelpers = useCanMoveHelpers(bridge, sessionId, child.head.providerName);
  const sections = useContext(ProviderSectionsContext)?.state;
  const commands = useContext(RunningCommandsContext);
  const moveHelper = commands?.moveHelper;
  const { isCommandTarget } = useSessionViews();
  const isWindowFocused = useWindowStore(
    props.context.frameStore,
    (state) => state.isWindowFocused,
  );
  useLayoutEffect(() => {
    if (!isFocused || !isCommandTarget || !isWindowFocused) return undefined;
    return focusChildBackground(child, canMoveHelpers && moveHelper !== undefined, (target) => {
      moveHelper?.(child.childRunId, target);
    });
  }, [child, moveHelper, isFocused, isCommandTarget, isWindowFocused, canMoveHelpers]);
  const control = useCallback(
    async (act: PaletteRunControl, deliverFirst?: string): Promise<void> => {
      const runId = child.kind === "run" ? child.childRunId : child.runId;
      const expectedRunVersion = dispatcher.comparandFor(runId, child.runVersion);
      const admitted = dispatch({ runId: child.childRunId }, act, async (current) => {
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
        const subject = {
          targetRunId: runId,
          childRunId: child.childRunId,
          childHandle: child.childHandle,
          expectedRunVersion,
        };
        if (act === "interrupt") {
          const result = unwrapDaemonReply(
            await callDaemon(bridge, "agent.childRun.interrupt", {
              ...subject,
              clientIdempotencyKey: crypto.randomUUID(),
              ...(deliverFirst === undefined
                ? {}
                : { deliverFirst: heldIdAsWireId<QueueItemId>(deliverFirst) }),
            }),
          );
          if (deliverFirst !== undefined && result.alreadyEnded) {
            throw new Error("The turn ended before the message could be sent ahead");
          }
        } else {
          const result = unwrapDaemonReply(
            await callDaemon(bridge, "agent.childRun.paused.update", {
              ...subject,
              paused: act === "pause",
            }),
          );
          checkPauseOutcome(act, result.paused, result.holdLost === true);
        }
        return undefined;
      });
      const report = admitted.admitted && deliverFirst === undefined ? beginFeedback() : undefined;
      try {
        await settleRunControl(admitted, act, deliverFirst);
      } catch (error) {
        if (!report) throw error;
        report(refusedActWords(act, coerceToRefusal(error, "child-control")));
      }
    },
    [child, dispatch, bridge, dispatcher, beginFeedback],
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
    void control(act);
  };
  useInterruptKeybinding(
    "child",
    sessionStore,
    isFocused && controls.includes("interrupt") ? () => press("interrupt") : undefined,
  );
  const cause = runFailureWords(child.head.failureReason?.failureCause, useClockLocale());
  const status =
    child.state === "failed"
      ? cause === undefined
        ? "Failed"
        : "Failed · " + cause
      : (childActivityWords(child.head.activity) ?? "Thinking");
  return (
    <footer className="meridian-run-composer__foot">
      <WorkingLine
        key={child.childRunId}
        bridge={bridge}
        sessionId={sessionId}
        state={child.state}
        runId={child.childRunId}
        isChild
        childName={child.head.agentName ?? undefined}
        activity={status}
        startedAt={child.head.startedAt}
        stoppedAt={child.head.endedAt ?? readWireString(body?.["stateChangedAt"])}
        controls={controls.map((act) => ({
          control: act,
          press: () => press(act),
        }))}
      />
      {failure === undefined ? null : (
        <AnnouncedLine
          element="div"
          className="meridian-run-composer__failure"
          politeness="assertive"
          words={failure}
        />
      )}
      <PendingApprovals runId={child.childRunId} />
      {child.kind === "run" ? <GoalEditorDialog bridge={bridge} session={sessionStore} /> : null}
      {!child.head.canSteer ? null : (
        <SteerBox
          sessionStore={sessionStore}
          clock={clock}
          childHandle={child.childHandle}
          provider={
            sections?.status === "served"
              ? sections.sections.find((section) => section.provider === child.head.providerName)
              : undefined
          }
          onSteerQueued={props.onSteerQueued}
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
