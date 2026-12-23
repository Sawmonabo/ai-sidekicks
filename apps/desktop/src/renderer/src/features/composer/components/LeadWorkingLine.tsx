import { useContext, useMemo, useState, useSyncExternalStore } from "react";
import { ReleaseNotesButton } from "#renderer/components/ReleaseNotesButton/ReleaseNotesButton.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { childActivityWords } from "#renderer/lib/child-run-words.js";
import { isRunSettled } from "#renderer/lib/run-state.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import {
  createChildRunLinks,
  readChildRunLinks,
} from "#renderer/services/daemon/child-run-links.js";
import { usePushDrivenRead } from "#renderer/store/reads/hooks/usePushDrivenRead.js";
import { useSessionChildRunLinks } from "#renderer/store/session/hooks/useSessionChildRunLinks.js";
import {
  useSessionPartition,
  useSessionStore,
} from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { payloadOf } from "#renderer/store/session/entities/vocabulary.js";
import { selectStandingEvents, selectTranscript } from "#renderer/store/session/selectors.js";
import { RunningCommandsContext } from "#renderer/store/session/commands.js";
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
  const compacting = useSyncExternalStore(
    sessionContext.subscribe,
    sessionContext.readNewest,
  )?.isCompacting;
  const clock = useClock();
  const links = useSessionChildRunLinks(sessionStore, () =>
    createChildRunLinks(bridge, sessionStore, clock, readChildRunLinks),
  );
  const children = usePushDrivenRead(links);
  const liveChildren =
    children.kind === "loaded"
      ? children.value.children.filter((link) => !isRunSettled(link.state)).length
      : 0;
  const stopped =
    run === undefined && liveChildren > 0 && target.agentId !== undefined
      ? runForControls(resolveAddressedRun(runs, target.agentId, true))
      : undefined;
  const shown = run ?? stopped;
  const body = shown === undefined ? undefined : runs[shown.runId]?.body;
  const everything = useInterruptEverything(
    bridge,
    sessionStore,
    run !== undefined || liveChildren > 0,
  );
  const background =
    children.kind === "loaded"
      ? children.value.children.filter(
          (link) =>
            link.kind === "providerChild" && link.isInBackground && !isRunSettled(link.state),
        ).length
      : 0;
  const rows = useContext(RunningCommandsContext)?.rows;
  const running = rows?.findLast(
    ({ command }) => command.runId === run?.runId && command.waitingInForeground,
  );
  const [failure, setFailure] = useState<Refusal>();
  const step = useSessionStore(sessionStore, (state) =>
    shown === undefined
      ? undefined
      : selectTranscript(state).findLast(
          (event) =>
            event.kind === "agent.toolCall.invoked" && event.payload?.["runId"] === shown.runId,
        ),
  );
  const action = step === undefined ? undefined : payloadOf(step, "agent.toolCall.invoked")?.action;
  const words = childActivityWords(action ?? null);
  const activity = compacting
    ? "Compacting…"
    : run === undefined
      ? words
      : run.state === "starting" || run.state === "queued"
        ? "Sending…"
        : run.state === "waitingForApproval"
          ? "Waiting for approval"
          : run.state === "waitingForInput"
            ? "Waiting for an answer"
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
    run === undefined &&
    activity === undefined &&
    liveChildren === 0 &&
    failure === undefined &&
    everything.failures.length === 0 &&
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
          <ReleaseNotesButton address={update.releaseNotesAddress} />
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
        turnId={readWireString(body?.["providerTurnId"])}
        startedAt={readWireString(body?.["turnStartedAt"])}
      >
        {run === undefined && liveChildren > 0 ? (
          <>
            <span>
              {liveChildren} {liveChildren === 1 ? "sidekick" : "sidekicks"} still running
            </span>
            <button
              className="meridian-running-list__action"
              type="button"
              title={everything.title}
              disabled={everything.busy}
              onClick={() => {
                setFailure(undefined);
                void everything
                  .stop()
                  .catch((reason: unknown) => setFailure(coerceToRefusal(reason, "lead-control")));
              }}
            >
              Interrupt everything
            </button>
          </>
        ) : background === 0 ? null : (
          <button
            className="meridian-running-list__action"
            type="button"
            onClick={() =>
              props.frameStore.paneOpenRequests.request({
                sessionId: sessionStore.sessionId,
                address: { kind: "agents" },
              })
            }
          >
            {background} in background
          </button>
        )}
        {runControlCommandRows(run).map((row) => {
          const interrupt = row.control === "interrupt";
          return (
            <button
              key={row.control}
              className="meridian-running-list__action"
              type="button"
              aria-pressed={
                interrupt ? undefined : run?.state === "pausing" || run?.state === "paused"
              }
              disabled={dispatchState.inFlightKeys.has(inFlightKeyFor(row, row.control))}
              onClick={() => {
                setFailure(undefined);
                void dispatchRunControlCommand(row, { run, dispatchState }).catch(
                  (reason: unknown) => setFailure(coerceToRefusal(reason, "lead-control")),
                );
              }}
            >
              {interrupt ? "Interrupt" : "Pause"}
            </button>
          );
        })}
      </WorkingLine>
      {failure === undefined ? null : <InlineRefusal {...failure} />}
      {everything.failures.map((outcome) => (
        <div role="alert" key={outcome.sessionId}>
          {outcome.sessionId === sessionStore.sessionId ? "Interrupt" : outcome.sessionId} ·{" "}
          {outcome.failure}
        </div>
      ))}
    </>
  );
}
