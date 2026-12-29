import { useContext, useLayoutEffect, useMemo, useRef, useSyncExternalStore } from "react";

import type { QueueItemId } from "@ai-sidekicks/contracts/run/queue";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { RunningCommandsContext } from "#renderer/store/session/commands.js";
import { ProviderSectionsContext } from "#renderer/store/providers/hooks/useProviderSections.js";
import { selectIsStreamingReasoning } from "#renderer/store/session/selectors.js";
import {
  useSessionEntity,
  useSessionStore,
} from "#renderer/store/session/hooks/useOpenSessionStore.js";
import {
  childActivityWords,
  childClockEnd,
  childClockStart,
  childFailureWords,
} from "#renderer/lib/child-run-words.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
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
import { draftLineCaretIn } from "../../draft-line/hooks/useComposerSendController.js";
import { useHeldDraft } from "../../hooks/useHeldDraft.js";
import { useServeComposerRequests } from "../../hooks/useServeComposerRequests.js";
import type { PaletteRunControl } from "../../run/controls/gating.js";
import { inFlightKeyFor } from "../../run/controls/keys.js";
import { runControlCallsOver } from "../../run/controls/hooks/useLeadRunControls.js";
import { useInterruptKeybinding } from "../../run/controls/hooks/useInterruptKeybinding.js";
import { useRunControlCommands } from "../../run/controls/hooks/useRunControlCommands.js";
import {
  useRunControlDispatch,
  type RunControlAdmission,
} from "../../run/controls/hooks/useRunControlDispatch.js";
import { useRunControlFeedback } from "../../run/controls/hooks/useRunControlFeedback.js";
import {
  admitRunControl,
  dispatchRunControlCommand,
  runControlCommandRows,
  settleRunControl,
  type RunControlCommandRow,
} from "../../run/controls/contributions/commands.js";
import { checkPauseOutcome } from "../../run/controls/services/dispatch.js";
import { SteerBox } from "./SteerBox.js";
import { steerFormsFor } from "../forms.js";

/** The child's working line. Steer always addresses the child's own queue. */
export function ChildControls(props: ChildConversationProps): React.JSX.Element {
  const { child, sessionStore, isFocused } = props;
  const { bridge, draftStore } = props.context;
  const { sessionId } = sessionStore;
  const body = useSessionEntity(props.context.sessionStore ?? sessionStore, {
    kind: "run",
    id: child.childRunId,
  })?.body;
  const clock = useClock();
  const calls = useMemo(() => runControlCallsOver(bridge), [bridge]);
  const dispatchState = useRunControlDispatch(bridge, calls);
  const { dispatcher, dispatch } = dispatchState;
  const run = {
    isChild: true,
    runId: child.childRunId,
    state: child.state,
    runVersion: child.runVersion,
  };
  // An imported interruption has no held helper to interrupt again.
  const controlRun =
    child.kind === "providerChild" && child.state === "interrupted" && !props.isStopTarget
      ? undefined
      : run;
  const controls = runControlCommandRows(controlRun);
  const { failure, refused, beginFeedback } = useRunControlFeedback(
    sessionStore,
    controls.length > 0 ? child.childRunId : undefined,
  );
  const canMoveHelpers = useCanMoveHelpers(bridge, sessionId, child.head.providerName);
  const sections = useContext(ProviderSectionsContext)?.state;
  const commandProvider = child.kind === "run" ? child.commandProvider : child.head.providerName;
  const commands = useContext(RunningCommandsContext);
  const { isCommandTarget } = useSessionViews();
  const isWindowFocused = useWindowStore(
    props.context.frameStore,
    (state) => state.isWindowFocused,
  );
  useLayoutEffect(() => {
    if (!isFocused || !isCommandTarget || !isWindowFocused) return undefined;
    return focusChildBackground(
      child,
      canMoveHelpers && commands !== undefined,
      (target) => {
        commands?.moveHelper(
          target.kind === "bridge" ? target.wait.childRunId : child.childRunId,
          target,
        );
      },
      commands?.bridgeWaits ?? [],
    );
  }, [child, commands, isFocused, isCommandTarget, isWindowFocused, canMoveHelpers]);
  const admitChild = (act: PaletteRunControl, deliverFirst?: string): RunControlAdmission => {
    if (child.kind === "run") return admitRunControl(dispatchState, run, act, deliverFirst);
    const expectedRunVersion = dispatcher.comparandFor(child.runId, child.runVersion);
    return dispatch(run, act, async () => {
      const subject = {
        targetRunId: child.runId,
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
  };
  const input = { run: controlRun, dispatchState, admitChild, beginFeedback };
  useRunControlCommands(input);
  const draftKey = steerDraftKey(sessionId, child.childHandle);
  const region = useRef<HTMLElement | null>(null);
  const lineCaret = useMemo(
    () =>
      draftLineCaretIn(region, clock, (root) =>
        root.querySelector<HTMLTextAreaElement>(".meridian-run-composer__body textarea"),
      ),
    [clock],
  );
  const { heldDraft, reading } = useHeldDraft(bridge, sessionStore, draftStore, child.childHandle);
  const forms = steerFormsFor(sessionStore.heldValues);
  const returned = useSyncExternalStore(forms.subscribe, () => forms.nextEdit(child.childHandle));
  const editing = useServeComposerRequests(
    sessionStore,
    draftStore,
    heldDraft,
    (queueItemId) =>
      settleRunControl(admitChild("interrupt", queueItemId), "interrupt", queueItemId),
    lineCaret,
    undefined,
    draftKey,
  );
  const press = (row: RunControlCommandRow) => {
    void dispatchRunControlCommand(row, input);
  };
  const interrupt = controls.find((row) => row.control === "interrupt");
  useInterruptKeybinding(
    "child",
    sessionStore,
    isFocused && interrupt ? () => press(interrupt) : undefined,
  );
  const cause = childFailureWords(child.head, useClockLocale());
  const words = childActivityWords(child.head.activity, child.state);
  const isThinking = useSessionStore(
    sessionStore,
    (state) =>
      child.state === "running" &&
      child.head.stopTrigger !== "tokenLimit" &&
      words !== undefined &&
      !commands?.rows.some(
        ({ command }) => command.runId === child.childRunId && command.waitingInForeground,
      ) &&
      selectIsStreamingReasoning(state, child.childRunId),
  );
  const status =
    child.state === "failed"
      ? cause === undefined
        ? "Failed"
        : "Failed · " + cause
      : child.head.stopTrigger === "tokenLimit"
        ? "Token limit reached"
        : (words ?? (child.state === "running" ? "Thinking" : undefined));
  return (
    <footer ref={region} className="meridian-run-composer__foot">
      <WorkingLine
        key={child.childRunId}
        bridge={bridge}
        sessionId={sessionId}
        state={child.state}
        runId={child.childRunId}
        isChild
        childName={child.head.agentName ?? undefined}
        activity={status}
        isThinking={isThinking}
        startedAt={childClockStart(child)}
        stoppedAt={childClockEnd(child, body?.["stateChangedAt"])}
        liveChildren={props.liveChildren ?? 0}
        controls={controls.map((row) => ({
          control: row.control,
          refusal: row.control === refused?.control ? refused.words : undefined,
          disabled: dispatchState.inFlightKeys.has(inFlightKeyFor(row, row.control)),
          press: () => press(row),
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
      {reading.saveRefusal && !reading.saveWasShown ? (
        <AnnouncedLine
          element="div"
          className="meridian-run-composer__failure"
          politeness="assertive"
          words="Couldn't save draft"
        />
      ) : null}
      {child.kind === "run" ? <GoalEditorDialog bridge={bridge} session={sessionStore} /> : null}
      {!child.head.canSteer && !heldDraft.hasContent && !editing && !returned ? null : (
        <SteerBox
          canSteer={child.head.canSteer}
          bridge={bridge}
          heldDraft={heldDraft}
          lineCaret={lineCaret}
          sessionStore={sessionStore}
          clock={clock}
          childHandle={child.childHandle}
          provider={
            sections?.status === "served"
              ? sections.sections.find((section) => section.provider === commandProvider)
              : undefined
          }
          onSteerQueued={props.onSteerQueued}
          agent={
            child.kind === "run"
              ? {
                  id: child.agentId,
                  bridge,
                  providerId: commandProvider,
                  bindingRevision: child.bindingRevision,
                }
              : undefined
          }
          agentName={child.head.agentName}
          dispatcher={dispatcher}
          draftStore={draftStore}
          editor={editing?.draftStore}
        />
      )}
    </footer>
  );
}
