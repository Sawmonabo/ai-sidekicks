import { useEffect, useReducer, useState } from "react";
import type {
  AgentRunRecoveryRequestedPayload,
  RunRecoveryChoice,
  RunStateStreamFrame,
} from "@ai-sidekicks/contracts/run/control";
import { RUN_STATE_EVENT_STREAM } from "#shared/daemon/streams.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { quantity } from "#renderer/components/RestorePrompt/preview.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import "./RecoveryQuestion.css";

/** The run stream restates every open question on join, including a child waiting for input. */
export function RecoveryQuestion({
  bridge,
  sessionStore,
}: RecoveryProps): React.JSX.Element | null {
  const clock = useClock();
  const [revision, reopen] = useReducer((value: number) => value + 1, 0);
  const [first, setFirst] = useState<AgentRunRecoveryRequestedPayload>();
  const [failure, setFailure] = useState<Refusal>();
  useEffect(() => {
    const questions = new Map<string, AgentRunRecoveryRequestedPayload>();
    return openReopeningSubscription({
      signal: bridge.transportReconnect,
      subject: RUN_STATE_EVENT_STREAM,
      firstOpenFailure: "refuseAndRetry",
      clock,
      open: (deliver, onEnded) => {
        questions.clear();
        setFirst(undefined);
        return bridge.daemon.subscribe(
          RUN_STATE_EVENT_STREAM,
          { sessionId: heldIdAsWireId(sessionStore.sessionId) },
          deliver,
          onEnded,
        );
      },
      onFrame: (payload) => {
        const frame = payload as RunStateStreamFrame;
        if (frame.kind === "behind") {
          // A jump to the head can skip a resolution. A fresh join restates all open questions.
          questions.clear();
          reopen();
        } else {
          for (const { event } of frame.changes) {
            if ("question" in event) {
              questions.set(event.runId, event);
            } else if (
              "choice" in event ||
              ("newState" in event && event.newState !== "waitingForInput")
            ) {
              questions.delete(event.runId);
            }
          }
        }
        setFirst(questions.values().next().value);
      },
      onReopenRefusal: setFailure,
    });
  }, [bridge, sessionStore, clock, revision]);
  if (failure !== undefined) {
    return (
      <AnnouncedLine
        element="div"
        politeness="assertive"
        words={refusalCause(failure.code, undefined, failure.detail)}
      />
    );
  }
  return first === undefined ? null : (
    <RecoveryChoice key={first.runId + first.question.kind} bridge={bridge} request={first} />
  );
}

type RecoveryProps = Pick<ComposerProps, "bridge" | "sessionStore">;

function RecoveryChoice({
  bridge,
  request,
}: Pick<RecoveryProps, "bridge"> & {
  readonly request: AgentRunRecoveryRequestedPayload;
}): React.JSX.Element {
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string>();
  const provider = providerNameOf(useProviderSections(), request.provider);
  const { question, runId } = request;
  const words =
    question.kind === "providerAhead"
      ? `${provider} did more than this session recorded before the restart.`
      : `${provider}'s record is missing the last ${quantity(question.missingTurns, "turn")}.`;
  async function resolve(choice: RunRecoveryChoice): Promise<void> {
    if (busy) {
      return;
    }
    setBusy(true);
    setFailure(undefined);
    const reply = await callDaemon(bridge, "agent.run.recovery.resolve", { runId, choice });
    // The resolution on the stream dismisses this card or replaces it with the next question.
    if (reply.status === "refused") {
      const { code, reason, detail } = reply.refusal;
      setFailure(refusalCause(code, reason, detail));
      setBusy(false);
    }
  }
  function action(choice: RunRecoveryChoice, label: string): React.JSX.Element {
    return (
      <button
        className="meridian-action-button meridian-action-button--compact"
        type="button"
        disabled={busy}
        onClick={() => {
          void resolve(choice);
        }}
      >
        {label}
      </button>
    );
  }
  return (
    <section className="meridian-recovery" aria-busy={busy}>
      <AnnouncedLine element="div" words={words} politeness="polite" />
      {failure === undefined ? null : (
        <AnnouncedLine element="div" words={failure} politeness="assertive" />
      )}
      <div className="meridian-recovery__choices">
        {question.kind === "providerAhead" ? (
          <>
            {action("keepProvider", "Keep what it did")}
            {action("undoToAgreed", "Undo to before it")}
          </>
        ) : (
          <>
            {action("continueProvider", `Continue from ${provider}'s record`)}
            {action("handOver", "Continue with a hand-over")}
          </>
        )}
      </div>
    </section>
  );
}
