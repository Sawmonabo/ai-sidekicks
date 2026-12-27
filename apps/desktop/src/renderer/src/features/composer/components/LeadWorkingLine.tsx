import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useContext, useMemo, useSyncExternalStore } from "react";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { ReleaseNotesButton } from "#renderer/components/ReleaseNotesButton/ReleaseNotesButton.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useRunControlFeedback } from "../run/controls/hooks/useRunControlFeedback.js";
import { useFasterModelRetry } from "../run/controls/hooks/useFasterModelRetry.js";
import type { RunNotices } from "../run/hooks/useRunNotices.js";
import { useProviderRetry } from "../run/hooks/useProviderRetry.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { childActivityWords } from "#renderer/lib/child-run-words.js";
import { toolDisplayName, toolLabelOf } from "#renderer/lib/tool-labels.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { knownRefusalCause, refusedActWords } from "#renderer/lib/code-words.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import {
  createChildRunLinks,
  readChildRunLinks,
} from "#renderer/services/daemon/child-run-links.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { StreamedText } from "#renderer/store/session/apply/streamed-rows.js";
import { listedSessionName } from "#renderer/store/session/directory/display-title.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { usePushDrivenRead } from "#renderer/store/reads/hooks/usePushDrivenRead.js";
import { useSessionChildRunLinks } from "#renderer/store/session/hooks/useSessionChildRunLinks.js";
import {
  useSessionPartition,
  useSessionStore,
} from "#renderer/store/session/hooks/useOpenSessionStore.js";
import {
  payloadOf,
  type SessionEventPayload,
} from "#renderer/store/session/entities/vocabulary.js";
import { selectStandingEvents, selectTranscript } from "#renderer/store/session/selectors.js";
import { RunningCommandsContext } from "#renderer/store/session/commands.js";
import { ComposerLeadContext } from "../chips/hooks/useComposerLead.js";
import type { FollowedSessionContext } from "../followed-session-context.js";
import { useComposerAddress } from "../hooks/useComposerAddress.js";
import { resolveAddressedRun } from "../addressed-run.js";
import { useInterruptEverything } from "../run/controls/hooks/useInterruptEverything.js";
import { leadRunOf, runForControls } from "../run/controls/lead-run.js";
import {
  dispatchRunControlCommand,
  runControlCommandRows,
} from "../run/controls/contributions/commands.js";
import type { RunControlDispatchState } from "../run/controls/hooks/useRunControlDispatch.js";
import { inFlightKeyFor } from "../run/controls/keys.js";
import { QuestionCount, useQuestionForMessage } from "../question-card/QueuedQuestions.js";
import { providerNotices } from "../provider-notices.js";
import { useMainProcessState } from "#renderer/store/window/hooks/useMainProcessState.js";
import { serviceBootStageOf } from "#renderer/store/window/main-process-state.js";
import { WorkingLine } from "./WorkingLine.js";

/** Show what the lead is doing and share the palette’s dispatcher with the inline controls. */
export function LeadWorkingLine(
  props: ComposerProps & {
    readonly dispatchState: RunControlDispatchState;
    readonly holds: RunNotices["holds"];
    readonly sessionContext: FollowedSessionContext;
  },
): React.JSX.Element | null {
  const { sessionStore, bridge, sessionContext, dispatchState } = props;
  const { connection } = useMainProcessState(props.frameStore);
  const stage = connection.kind === "unreported" ? "answered" : serviceBootStageOf(connection);
  const question = useQuestionForMessage();
  const sections = useProviderSections();
  const standing = useSessionStore(sessionStore, selectStandingEvents);
  const { warnings, update } = useMemo(() => providerNotices(standing), [standing]);
  const target = useComposerAddress(sessionStore);
  const runs = useSessionPartition(sessionStore, "run");
  const run = leadRunOf(target, runs);
  const { sentMessages } = sessionStore;
  const isSending = useSyncExternalStore(sentMessages.subscribe, () =>
    sentMessages
      .snapshot()
      .some(
        (entry) =>
          entry.kind === "sent" &&
          !entry.isReported &&
          entry.failedCopy === undefined &&
          entry.editOf === undefined,
      ),
  );
  const providerSwitch = useContext(ComposerLeadContext)?.providerSwitch;
  const locked = useConversationLock() !== undefined;
  const controls = runControlCommandRows(run, locked);
  const compacting = useSyncExternalStore(
    sessionContext.subscribe,
    sessionContext.readNewest,
  )?.isCompacting;
  const clock = useClock();
  const links = useSessionChildRunLinks(sessionStore, () =>
    createChildRunLinks(bridge, sessionStore, clock, readChildRunLinks),
  );
  const children = usePushDrivenRead(links);
  const liveChildren = children.kind === "loaded" ? children.value.counts.live : 0;
  const frozen =
    run === undefined && !isSending && children.kind === "loaded"
      ? children.value.interruptedLead
      : undefined;
  // Keep the turn clock and its last token reading mounted while the tree catches up.
  const stopped =
    run === undefined && frozen === undefined && !isSending && target.agentId !== undefined
      ? runForControls(resolveAddressedRun(runs, target.agentId, true))
      : undefined;
  const shown =
    run ?? stopped ?? (frozen && { runId: frozen.runId, state: "interrupted" as const });
  const body = shown === undefined ? undefined : runs[shown.runId]?.body;
  const turnId = readWireString(body?.["providerTurnId"]);
  const startedAt = frozen?.startedAt ?? readWireString(body?.["turnStartedAt"]);
  const canInterruptEverything = shown?.state === "interrupted" && liveChildren > 0;
  const turn = shown && structuralKey([shown.runId, turnId ?? "", startedAt ?? ""]);
  const { failure, beginFeedback } = useRunControlFeedback(
    sessionStore,
    run || canInterruptEverything ? turn : undefined,
  );
  const live = run?.state === "running" && stage === "answered" ? run : undefined;
  const notice = live && props.holds.get(live.runId);
  const hold = notice && (turnId === undefined || turnId === notice.turnId) ? notice : undefined;
  const retry = useFasterModelRetry({
    bridge,
    sessionStore,
    dispatchState,
    run: live,
    hold: !locked && providerSwitch === undefined ? hold : undefined,
    beginFeedback,
  });
  const retrying = useProviderRetry(sessionStore, live?.runId);
  const everything = useInterruptEverything(
    bridge,
    sessionStore,
    run !== undefined || liveChildren > 0,
    turn,
  );
  const directory = useSessionDirectory(
    sessionDirectoryFeedFor(bridge),
    everything.failures.length > 0,
  );
  const rows = useContext(RunningCommandsContext)?.rows;
  const running = rows?.findLast(
    ({ command }) => command.runId === run?.runId && command.waitingInForeground,
  );
  const words = useSessionStore(sessionStore, (state) => {
    if (shown === undefined || frozen !== undefined)
      return childActivityWords(frozen?.activity ?? null);
    const events = selectTranscript(state);
    const position = events.findLastIndex(
      (event) =>
        event.payload?.["runId"] === shown.runId &&
        (event.kind === "agent.turn.started" || event.kind === "agent.toolCall.invoked"),
    );
    const step = events[position];
    const opening = step && payloadOf(step, "agent.toolCall.invoked");
    if (!step || !opening) return undefined;
    // An older command may finish after this one. Only enrich the latest opening.
    let handoff: SessionEventPayload<"agent.toolCall.backgrounded"> | undefined;
    let result:
      | SessionEventPayload<"agent.toolCall.completed" | "agent.toolCall.failed">
      | undefined;
    let sessionWord: string | undefined;
    if (opening.toolCallId !== undefined) {
      for (let i = position + 1; i < events.length; i++) {
        const event = events[i]!;
        if (
          event.runStamp?.epoch !== step.runStamp?.epoch ||
          event.payload?.["runId"] !== shown.runId ||
          event.payload["toolCallId"] !== opening.toolCallId
        )
          continue;
        if (event.kind === "agent.toolCall.backgrounded") handoff = payloadOf(event, event.kind);
        else if (event.kind === "session.tool.updated") {
          const update = payloadOf(event, event.kind);
          if (update && "word" in update) sessionWord = update.word;
        } else if (
          event.kind === "agent.toolCall.completed" ||
          event.kind === "agent.toolCall.failed"
        ) {
          const end = payloadOf(event, event.kind);
          if (end?.taskId === undefined || end.taskId === handoff?.taskId) result = end;
        }
      }
    }
    const action = result?.action ?? handoff?.action ?? opening.action;
    return childActivityWords(
      action?.kind === "tool"
        ? {
            ...action,
            subject: sessionWord ?? toolDisplayName(toolLabelOf(opening, result, handoff)),
          }
        : (action ?? null),
    );
  });
  const isThinking = useSessionStore(sessionStore, (state) => {
    if (run?.state !== "running" || !words || compacting || running) return false;
    const last = selectTranscript(state).findLast(
      (event) =>
        event.payload?.["runId"] === run.runId &&
        (event.kind === "agent.thinking.updated" ||
          event.kind === "agent.message.sent" ||
          event.kind === "agent.toolCall.invoked"),
    );
    const content = last?.kind === "agent.thinking.updated" ? last.content : undefined;
    return (
      content?.status === "available" &&
      content.body instanceof StreamedText &&
      !content.body.isComplete
    );
  });
  const activity = hold
    ? "Giving this request a little extra thought"
    : retrying
      ? "Retrying…"
      : compacting
        ? "Compacting…"
        : shown === undefined
          ? isSending
            ? "Sending…"
            : undefined
          : running !== undefined
            ? "Running " + running.command.name
            : words === undefined
              ? "Thinking"
              : words.slice(0, 1).toUpperCase() + words.slice(1);
  if (
    stage === "answered" &&
    question === undefined &&
    update === undefined &&
    warnings.length === 0 &&
    providerSwitch === undefined &&
    activity === undefined &&
    failure === undefined &&
    everything.failures.length === 0 &&
    everything.summary === undefined &&
    !rows?.length
  ) {
    return null;
  }
  return (
    <>
      {update === undefined ? null : (
        <div className="meridian-working-line__update">
          {providerNameOf(sections, update.provider)} updated ·{" "}
          <WireFigure value={update.fromVersion} /> → <WireFigure value={update.toVersion} /> ·{" "}
          <ReleaseNotesButton
            onOpen={() => bridge.native.openExternal(update.releaseNotesAddress)}
          />
        </div>
      )}
      <WorkingLine
        connectionStage={stage}
        questionCount={question === undefined ? undefined : <QuestionCount />}
        warnings={warnings}
        key={shown?.runId ?? sessionStore.sessionId}
        bridge={bridge}
        sessionId={sessionStore.sessionId}
        runId={shown?.runId}
        state={shown?.state}
        activity={activity}
        isThinking={!hold && !retrying && isThinking}
        confirmation={retry.confirmation}
        switchingTo={providerSwitch?.name}
        turnId={turnId}
        startedAt={startedAt}
        stoppedAt={frozen?.interruptedAt ?? readWireString(body?.["stateChangedAt"])}
        tokensReceived={frozen?.tokensReceived}
        liveChildren={liveChildren}
        controls={controls.map((row) => ({
          control: row.control,
          disabled:
            (providerSwitch !== undefined &&
              (providerSwitch.interrupt === undefined || providerSwitch.isWriting)) ||
            dispatchState.inFlightKeys.has(inFlightKeyFor(row, row.control)),
          press: () => {
            void dispatchRunControlCommand(row, { run, locked, dispatchState, beginFeedback });
          },
        }))}
      >
        {retry.action}
        {canInterruptEverything ? (
          <HoverLabel text={everything.title} textRole="description">
            <button
              className="meridian-clickable-word"
              type="button"
              disabled={everything.busy}
              onClick={() => {
                const report = beginFeedback();
                void everything
                  .stop()
                  .catch((reason: unknown) =>
                    report(
                      refusedActWords(
                        "interrupt everything",
                        coerceToRefusal(reason, "lead-control"),
                      ),
                    ),
                  );
              }}
            >
              Interrupt everything
            </button>
          </HoverLabel>
        ) : null}
        {providerSwitch?.interrupt !== undefined &&
        controls.some((row) => row.control === "interrupt") ? (
          <button
            className="meridian-clickable-word"
            type="button"
            disabled={providerSwitch.isWriting || dispatchState.inFlightKeys.size > 0}
            onClick={providerSwitch.interrupt}
          >
            Interrupt and switch
          </button>
        ) : null}
      </WorkingLine>
      {failure === undefined ? null : (
        <AnnouncedLine
          element="div"
          className="meridian-composer-control-failure"
          politeness="assertive"
          words={failure}
        />
      )}
      {everything.summary === undefined && everything.failures.length === 0 ? null : (
        <div className="meridian-composer-control-failure">
          {everything.summary}
          {everything.failures.map((outcome) => {
            const name =
              outcome.sessionId === sessionStore.sessionId
                ? undefined
                : listedSessionName(directory, outcome.sessionId);
            const cause = outcome.failure && knownRefusalCause(outcome.failure);
            return (
              <AnnouncedLine
                key={outcome.sessionId}
                attempt={outcome}
                element="div"
                politeness="assertive"
                words={["Couldn't interrupt", name, cause].filter(Boolean).join(" · ")}
              />
            );
          })}
          <button
            type="button"
            className="meridian-clickable-word"
            aria-label="Dismiss this notice"
            onClick={everything.dismiss}
          >
            <Glyph name="close" />
          </button>
        </div>
      )}
    </>
  );
}
