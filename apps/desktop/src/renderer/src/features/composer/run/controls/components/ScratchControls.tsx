import { useLayoutEffect } from "react";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useRunControlFeedback } from "../hooks/useRunControlFeedback.js";
import type { ScratchControlProps } from "#renderer/registries/composer/registry.js";
import {
  useSessionPartition,
  useSessionStore,
} from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectTranscript } from "#renderer/store/session/selectors.js";
import {
  QuestionProvider,
  SessionPrompts,
} from "#renderer/features/composer/question-card/SessionQuestions.js";
import { useComposerAddress } from "#renderer/features/composer/hooks/useComposerAddress.js";
import {
  dispatchRunControlCommand,
  runControlCommandRows,
  type RunControlCommandRow,
} from "../contributions/commands.js";
import type { RunControlDispatchState } from "../hooks/useRunControlDispatch.js";
import { useComposerDraftText } from "#renderer/features/composer/hooks/useComposerDraftText.js";
import { composerDraftKey } from "#renderer/features/composer/draft-line/draft-key.js";
import { leadRunOf, runForControls } from "../lead-run.js";
import { RUN_CONTROL_PRESENTATION } from "../presentation.js";
import { inFlightKeyFor } from "../keys.js";

/** Use the queue admission to keep the interrupted reading after the lead has gone idle. */
export function ScratchControls(
  props: ScratchControlProps & {
    readonly dispatchState: RunControlDispatchState;
    readonly needsLine: boolean;
    readonly children: React.ReactNode;
  },
): React.JSX.Element {
  const { bridge, sessionStore, item, interrupt } = props;
  const { dispatchState } = props;
  const draft = useComposerDraftText(props.draftStore, composerDraftKey(sessionStore.sessionId));
  const composing = props.needsLine || draft.text.length !== 0;
  const target = useComposerAddress(sessionStore);
  const runs = useSessionPartition(sessionStore, "run");
  const admitted = useSessionStore(sessionStore, (state) =>
    item === undefined
      ? undefined
      : selectTranscript(state).findLast(
          (event) =>
            event.kind === "agent.queueItem.admitted" &&
            event.payload?.["queueItemId"] === item.queueItemId,
        )?.payload?.["runId"],
  );
  const run =
    leadRunOf(target, runs) ??
    (typeof admitted === "string" ? runForControls(runs[admitted]) : undefined);
  const controls = runControlCommandRows(run);
  const running = controls.length > 0;
  const { failure, beginFeedback } = useRunControlFeedback(
    sessionStore,
    running ? run?.runId : undefined,
  );
  const perform = (row: RunControlCommandRow): Promise<void> =>
    dispatchRunControlCommand(row, { run, dispatchState, beginFeedback });
  const stop = controls.find((row) => row.control === "interrupt");
  const latest = useLatestRef({ perform, stop });
  useLayoutEffect(() => {
    if (!running) return undefined;
    interrupt.current = () => {
      const command = latest.current;
      if (command.stop !== undefined) void command.perform(command.stop);
    };
    return () => {
      interrupt.current = undefined;
    };
  }, [interrupt, running, latest]);
  return (
    <QuestionProvider bridge={bridge} frameStore={props.frameStore} sessionStore={sessionStore}>
      {!composing && props.prompt}
      <div className="meridian-agent-inline">
        {!composing && props.renderAction(running)}
        {controls.map((row, index) => (
          <span key={row.control}>
            {index !== 0 && " · "}
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={dispatchState.inFlightKeys.has(inFlightKeyFor(row, row.control))}
              onClick={() => {
                void perform(row);
              }}
            >
              {row.control === "interrupt"
                ? "Interrupt"
                : RUN_CONTROL_PRESENTATION[row.control].label}
            </button>
          </span>
        ))}
        {run?.state === "interrupted" && (
          <AnnouncedLine element="span" words="Interrupted · waiting" politeness="polite" />
        )}
      </div>
      {failure !== undefined && <CatalogFailure words={failure} />}
      {props.conversation}
      {composing ? props.children : <SessionPrompts />}
    </QuestionProvider>
  );
}
