import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { useDeadlineWake } from "#renderer/hooks/useDeadlineWake.js";
import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useContext, useMemo, useSyncExternalStore } from "react";
import type { QuotaContinuation } from "@ai-sidekicks/contracts/session/inspector";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { parseInstant } from "#renderer/lib/instant.js";
import { formatDateTime, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { useRunControlFeedback } from "../run/controls/hooks/useRunControlFeedback.js";
import { useFasterModelRetry } from "../run/controls/hooks/useFasterModelRetry.js";
import type { RunNotices } from "../run/hooks/useRunNotices.js";
import { useProviderRetry } from "../run/hooks/useProviderRetry.js";
import { childActivityWords } from "#renderer/lib/child-run-words.js";
import { toolDisplayName, toolLabelOf } from "#renderer/lib/tool-labels.js";
import { knownRefusalCause, refusedActWords } from "#renderer/lib/code-words.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { sessionContextFeed } from "#renderer/services/daemon/session/context-reading.js";
import { cancelQueueItem } from "#renderer/services/daemon/session/turn-input.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";
import { useSharedFeedState } from "#renderer/store/hooks/useSharedFeedState.js";
import { StreamedText } from "#renderer/store/session/apply/streamed-rows.js";
import { listedSessionName } from "#renderer/store/session/directory/display-title.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import {
  payloadOf,
  type SessionEventPayload,
} from "#renderer/store/session/entities/vocabulary.js";
import { selectStandingEvents, selectTranscript } from "#renderer/store/session/selectors.js";
import { RunningCommandsContext } from "#renderer/store/session/commands.js";
import { ComposerLeadContext } from "../chips/hooks/useComposerLead.js";
import type { FollowedSessionContext } from "../followed-session-context.js";
import { useInterruptEverything } from "../run/controls/hooks/useInterruptEverything.js";
import {
  dispatchRunControlCommand,
  runControlCommandRows,
} from "../run/controls/contributions/commands.js";
import type { RunControlDispatchState } from "../run/controls/hooks/useRunControlDispatch.js";
import { inFlightKeyFor } from "../run/controls/keys.js";
import { QuestionCount, useQuestionForMessage } from "../question-card/QueuedQuestions.js";
import { providerWarnings } from "../provider-notices.js";
import { useMainProcessState } from "#renderer/store/window/hooks/useMainProcessState.js";
import { serviceBootStageOf } from "#renderer/store/window/main-process-state.js";
import { WorkingLine } from "./WorkingLine.js";

const CONTINUATION_WAIT = "Usage limit reached · Waiting to continue";

/** Show what the lead is doing and share the palette’s dispatcher with the inline controls. */
export function LeadWorkingLine(
  props: ComposerProps & {
    readonly dispatchState: RunControlDispatchState;
    readonly holds: RunNotices["holds"];
    readonly sessionContext: FollowedSessionContext;
  },
): React.JSX.Element | null {
  const { sessionStore, bridge, sessionContext, dispatchState } = props;
  const { connection, remote } = useMainProcessState(props.frameStore);
  const stage = connection.kind === "unreported" ? "answered" : serviceBootStageOf(connection);
  const question = useQuestionForMessage();
  const standing = useSessionStore(sessionStore, selectStandingEvents);
  const warnings = useMemo(() => providerWarnings(standing), [standing]);
  const everything = useInterruptEverything(bridge, sessionStore);
  const { run, shown, frozen, turn, turnId, startedAt, liveChildren, isSending } = everything;
  const providerSwitch = useContext(ComposerLeadContext)?.providerSwitch;
  const locked = useConversationLock() !== undefined;
  const controls = runControlCommandRows(run, locked);
  const compacting = useSyncExternalStore(
    sessionContext.subscribe,
    sessionContext.readNewest,
  )?.isCompacting;
  const sessionId = readSessionId(sessionStore.sessionId);
  const pending = useSharedFeedState(
    sessionId === undefined ? undefined : sessionContextFeed(bridge, sessionStore, sessionId),
    undefined,
    (state) => state?.quotaContinuation,
  );
  useAnnounceWhenChanged(pending ? CONTINUATION_WAIT : pending, "polite", {
    attempt: pending?.queueItemId,
    isReadSettlement: true,
  });
  const canInterruptEverything = shown?.state === "interrupted" && liveChildren > 0;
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
    (remote === undefined || remote.state === "connected") &&
    question === undefined &&
    !pending &&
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
      <WorkingLine
        connectionStage={stage}
        remote={remote}
        questionCount={question === undefined ? undefined : <QuestionCount />}
        quotaContinuation={
          pending && (
            <PendingContinuation key={pending.queueItemId} bridge={bridge} continuation={pending} />
          )
        }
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
        stoppedAt={everything.stoppedAt}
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
      <InterruptNotice bridge={bridge} sessionStore={sessionStore} everything={everything} />
    </>
  );
}

/** A detached pane whose console is closed has no working line to host the same action. */
export function DetachedInterrupt({
  bridge,
  sessionStore,
}: Pick<ComposerProps, "bridge" | "sessionStore">): React.JSX.Element {
  const everything = useInterruptEverything(bridge, sessionStore);
  return <InterruptNotice bridge={bridge} sessionStore={sessionStore} everything={everything} />;
}

/** The service owns the wait and clears it on cancellation, intervention or delivery. */
function PendingContinuation({
  bridge,
  continuation,
}: Pick<ComposerProps, "bridge"> & {
  readonly continuation: QuotaContinuation;
}): React.JSX.Element {
  const cancel = useRowEdit();
  const locale = useClockLocale();
  const { resetsAt } = continuation;
  const reset = resetsAt && parseInstant(resetsAt);
  const deadline = reset && reset.kind === "instant" ? reset.epochMilliseconds : undefined;
  const now = useDeadlineWake(useClock(), deadline === undefined ? [] : [deadline]);
  return (
    <>
      <span>{CONTINUATION_WAIT}</span>
      {resetsAt && deadline !== undefined && deadline > now && (
        <span>
          Reset expected{" "}
          <WireFigure
            value={formatDateTime(resetsAt, locale)}
            hoverLabel={formatZonedDateTime(resetsAt, locale)}
          />
        </span>
      )}
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={cancel.pending}
        onClick={() =>
          cancel.submit(() => cancelQueueItem(bridge, { queueItemId: continuation.queueItemId }))
        }
      >
        {cancel.pending ? "Canceling…" : "Cancel"}
      </button>
      {cancel.refusal && (
        <AnnouncedLine
          element="span"
          className="meridian-composer-control-failure"
          politeness="assertive"
          words={refusedActWords("cancel automatic continuation", cancel.refusal)}
        />
      )}
    </>
  );
}

function InterruptNotice({
  bridge,
  sessionStore,
  everything,
}: Pick<ComposerProps, "bridge" | "sessionStore"> & {
  readonly everything: ReturnType<typeof useInterruptEverything>;
}): React.JSX.Element | null {
  const directory = useSessionDirectory(
    sessionDirectoryFeedFor(bridge),
    everything.failures.length > 0,
  );
  if (everything.summary === undefined && everything.failures.length === 0) return null;
  return (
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
  );
}
