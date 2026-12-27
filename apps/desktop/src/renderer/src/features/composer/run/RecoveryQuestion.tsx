import { useEffect, useRef, useState } from "react";
import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useDismissCompletionOnCard } from "#renderer/hooks/useComposerControls.js";
import type { RunRecoveryPrompt, RunRecoveryChoice } from "@ai-sidekicks/contracts/run/control";
import type { RunNotices } from "./hooks/useRunNotices.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { RestorePrompt } from "#renderer/components/RestorePrompt/RestorePrompt.js";
import { useRestorePrompt } from "#renderer/services/daemon/session/hooks/useRestorePrompt.js";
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
  sessionStore,
  first,
  failure,
}: Pick<ComposerProps, "bridge" | "sessionStore"> &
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
    <RecoveryChoice
      key={first.questionId}
      bridge={bridge}
      sessionStore={sessionStore}
      prompt={first}
    />
  );
}

function RecoveryChoice({
  bridge,
  sessionStore,
  prompt,
}: Pick<ComposerProps, "bridge" | "sessionStore"> & {
  readonly prompt: RunRecoveryPrompt;
}): React.JSX.Element | null {
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string>();
  const { questionId, interrupted, recovery } = prompt;
  const provider = providerNameOf(useProviderSections(), recovery.provider);
  const { question, runId, subagentId, undoUnavailable } = recovery;
  const helper = subagentId !== undefined;
  const location = `recovery:${questionId}`;
  const {
    restore: sessionUndo,
    prompt: restore,
    checkingReceipt,
  } = useRestorePrompt(sessionStore, location);
  const preview = useRef<AbortController | undefined>(undefined);
  useEffect(() => () => preview.current?.abort(), []);
  useDismissCompletionOnCard(runId);
  const lock = useConversationLock();
  const blocked =
    lock !== undefined && !(lock.writer === "diverged" && question.kind === "terminalChanged");
  const words =
    question.kind === "terminalChanged"
      ? `The desktop and terminal histories differ. ${question.terminalTurns === 0 ? "The terminal is missing saved messages." : `The terminal has ${quantity(question.terminalTurns, "turn")} to add.`} Continue from the terminal or send a summary of this session to a new conversation. Both histories stay saved.`
      : question.kind === "providerAhead"
        ? helper
          ? `A Sidekick did more in ${provider} than this session recorded before the restart. ${undoUnavailable ?? "Undo only removes this Sidekick’s extra work and verified file changes. Other changes stay in place."}`
          : `${provider} did more than this session recorded before the restart.`
        : helper
          ? `${provider} is missing the last ${quantity(question.missingTurns, "turn")} from this Sidekick’s conversation. Continue from the record it has.`
          : `${provider}'s record is missing the last ${quantity(question.missingTurns, "turn")}.`;
  async function resolve(choice: RunRecoveryChoice): Promise<void> {
    if (busy || blocked) {
      return;
    }
    setBusy(true);
    setFailure(undefined);
    if (choice === "undoToAgreed") {
      const controller = new AbortController();
      preview.current = controller;
      const problem = await sessionUndo.beginRecovery(
        location,
        { runId, questionId },
        controller.signal,
      );
      if (!controller.signal.aborted) {
        preview.current = undefined;
        setFailure(problem);
        setBusy(false);
      }
      return;
    }
    const reply = await callDaemon(bridge, "agent.run.recovery.resolve", {
      runId,
      questionId,
      choice,
      ...(question.kind === "terminalChanged" ? { revision: question.revision } : {}),
    });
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
        disabled={busy || blocked}
        onClick={() => {
          void resolve(choice);
        }}
      >
        {label}
      </button>
    );
  }
  // The session header owns this answer until the original receipt settles.
  if (checkingReceipt) return null;
  if (restore !== undefined && restore.reading.phase !== "failed") {
    return <RestorePrompt {...restore} />;
  }
  const problem = failure ?? restore?.reading.failure;
  const retry =
    interrupted && !busy && !problem
      ? question.kind === "providerAhead"
        ? "The run stopped. Review the undo again."
        : "The run stopped. You can retry the hand-over."
      : undefined;
  return (
    <section className="meridian-recovery" aria-busy={busy}>
      <AnnouncedLine
        element="div"
        words={retry ? `${words} ${retry}` : words}
        politeness="polite"
      />
      {problem === undefined ? null : (
        <AnnouncedLine element="div" words={problem} politeness="assertive" />
      )}
      <div className="meridian-recovery__choices">
        {question.kind === "providerAhead" ? (
          <>
            {interrupted ? null : action("keepProvider", "Keep what it did")}
            {undoUnavailable === undefined
              ? action("undoToAgreed", helper ? "Review Sidekick undo" : "Undo to before it")
              : null}
          </>
        ) : (
          <>
            {interrupted
              ? null
              : action(
                  "continueProvider",
                  question.kind === "terminalChanged"
                    ? "Continue from terminal"
                    : `Continue from ${provider}'s record`,
                )}
            {helper
              ? null
              : action(
                  "handOver",
                  question.kind === "terminalChanged"
                    ? "Send summary to a new conversation"
                    : "Continue with a hand-over",
                )}
          </>
        )}
      </div>
    </section>
  );
}
