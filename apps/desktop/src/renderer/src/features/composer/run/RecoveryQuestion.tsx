import { useState } from "react";
import type {
  AgentRunRecoveryRequestedPayload,
  RunRecoveryChoice,
} from "@ai-sidekicks/contracts/run/control";
import type { RunNotices } from "./hooks/useRunNotices.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { quantity } from "#renderer/lib/wire/figures.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import "./RecoveryQuestion.css";

/** The first open recovery question, including one for a waiting child. */
export function RecoveryQuestion({
  bridge,
  first,
  failure,
}: Pick<ComposerProps, "bridge"> &
  Pick<RunNotices, "first" | "failure">): React.JSX.Element | null {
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

function RecoveryChoice({
  bridge,
  request,
}: Pick<ComposerProps, "bridge"> & {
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
