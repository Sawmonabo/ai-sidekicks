import { useCallback, useId, useState } from "react";

import type { WorkflowRunSummary } from "@ai-sidekicks/contracts/workflow/run/list";

import { Chip } from "#renderer/components/Chip/Chip.js";
import { FigureSentence } from "#renderer/components/FigureSentence/FigureSentence.js";
import type { FigureSentencePart } from "#renderer/lib/figure-sentence.js";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import { formatCount, formatUnitDuration } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { DayClockFigure } from "#renderer/components/DayClockFigure/DayClockFigure.js";
import { RunStatusChip } from "../../components/RunStatusChip.js";
import { useWorkflowCall, type WorkflowCallState } from "../../hooks/useWorkflowCall.js";
import { costWithPayer, type PayerReading } from "../cost.js";
import { runDurationWords } from "../duration.js";
import { RunControl } from "../../components/RunControl.js";
import { deleteRunAvailability, isGoing } from "../controls.js";
import { TRIGGER_KIND_WORDS, startedByWords } from "../../words.js";
import { useInViewMarks } from "../hooks/useInViewMarks.js";
import { RunLiveDot } from "./RunLiveDot.js";
import { ActionButton } from "../../components/ActionButton.js";

/** What the runs table is drawn from and where a row leads. */
export interface RunsTableProps {
  readonly runs: readonly WorkflowRunSummary[];
  readonly payerOf: (providerAccountId: string) => PayerReading;
  readonly bridge: PlatformBridge;
  readonly onOpenRun: (workflowRunId: string) => void;
  /**
   * Called once a delete is served, so the list is read again and the row goes even while the
   * workflow stream that would have said so is down.
   */
  readonly onRunDeleted: () => void;
  /** The instant a going run's time so far is counted to and its start's day is named from. */
  readonly nowMs: number;
}

/**
 * The runs table, newest first, one row per run, each reading the workflow's name, the status
 * chip, the trigger, who or what started it, when, how long it took, how many steps it ran and
 * what it cost with the account that paid, and one act, `Delete run`, beside the `Keep` mark of a
 * kept run. A going run's step cell says where it is — `4 of 9 · run tests` — and its time cell
 * counts the time so far, and both go back to the finished figures when it ends; a failed run
 * parked on its failed step draws no time. A run parked on a spent account names the instant it
 * resumes itself, or that none is armed.
 */
export function RunsTable(props: RunsTableProps): React.JSX.Element {
  // One observer holds every going row's live dot still while it is scrolled out of view.
  const markInView = useInViewMarks();
  return (
    <table className="meridian-workflows-runs__table">
      <thead>
        <tr>
          <th scope="col">Workflow</th>
          <th scope="col">Status</th>
          <th scope="col">Trigger</th>
          <th scope="col">Started by</th>
          <th scope="col">Started at</th>
          <th scope="col">Duration</th>
          <th scope="col">Steps</th>
          <th scope="col">Cost</th>
          {/* The row's control column carries no heading; each control names its own act. */}
          <td />
        </tr>
      </thead>
      <tbody>
        {props.runs.map((run) => (
          <RunRow key={run.workflowRunId} run={run} markInView={markInView} {...props} />
        ))}
      </tbody>
    </table>
  );
}

function RunRow(
  props: RunsTableProps & {
    readonly run: WorkflowRunSummary;
    readonly markInView: (element: HTMLElement | null) => (() => void) | undefined;
  },
): React.JSX.Element {
  const { run } = props;
  const clockLocale = useClockLocale();
  const [isConfirming, setIsConfirming] = useState(false);
  const closeConfirm = useCallback(() => {
    setIsConfirming(false);
  }, []);
  const remove = useWorkflowCall(
    () => callDaemon(props.bridge, "workflow.run.delete", { workflowRunId: run.workflowRunId }),
    props.onRunDeleted,
  );
  // Once a delete is sent the confirm takes no second press; the row goes when the list is read
  // again after the delete is served.
  const isDeleteSent = remove.state.kind === "sending" || remove.state.kind === "done";
  return (
    <tr>
      <th scope="row">
        <button
          type="button"
          className="meridian-workflow-run__link meridian-link-button"
          onClick={() => {
            props.onOpenRun(run.workflowRunId);
          }}
        >
          {run.definitionName}
        </button>
      </th>
      <td>
        <span className="meridian-workflows-runs__status">
          {isGoing(run.status) ? <RunLiveDot markInView={props.markInView} /> : null}
          <RunStatusChip status={run.status} waitCause={run.waitCause} />
          {run.waitCause === "account" ? (
            <span className="meridian-workflows-runs__park">
              {run.resumeAt === undefined ? (
                "parked · awaiting resume"
              ) : (
                <>
                  parked · resumes{" "}
                  <DayClockFigure at={run.resumeAt} nowMs={props.nowMs} locale={clockLocale} />
                </>
              )}
            </span>
          ) : null}
        </span>
      </td>
      <td>{TRIGGER_KIND_WORDS[run.triggerKind]}</td>
      <td>{startedByWords(run.startedBy)}</td>
      <td>
        <DayClockFigure at={run.startedAt} nowMs={props.nowMs} locale={clockLocale} />
      </td>
      <td>
        <FigureSentence parts={rowDuration(run, props.nowMs)} />
      </td>
      <td>
        <FigureSentence
          parts={
            run.liveStep === undefined
              ? [{ wire: formatCount(run.stepCount) }]
              : liveStepWords(run.liveStep)
          }
        />
      </td>
      <td>
        <FigureSentence parts={costWithPayer(run.cost, props.payerOf)} />
      </td>
      <td>
        {run.keep ? <Chip label="Keep" /> : null}
        {isConfirming ? (
          <DeleteRunConfirm
            workflowName={run.definitionName}
            startedAt={run.startedAt}
            nowMs={props.nowMs}
            clockLocale={clockLocale}
            isSent={isDeleteSent}
            act={isDeleteSent ? DELETE_SENT : remove.state}
            onCancel={closeConfirm}
            onConfirm={() => {
              remove.take(undefined);
            }}
          />
        ) : (
          <RunControl
            label="Delete run"
            availability={deleteRunAvailability(run)}
            act={{ kind: "idle" }}
            onPress={() => {
              setIsConfirming(true);
            }}
          />
        )}
      </td>
    </tr>
  );
}

/**
 * `Delete run`'s confirm, asked once in place of the act: `Delete this run?` over the run's name,
 * its start and that it can't be undone; Escape closes it as `Cancel` does.
 */
function DeleteRunConfirm(props: {
  readonly workflowName: string;
  /** When the run started, the daemon's stamp, drawn as its row draws it. */
  readonly startedAt: string;
  readonly nowMs: number;
  readonly clockLocale: string;
  readonly isSent: boolean;
  readonly act: WorkflowCallState<unknown>;
  readonly onCancel: () => void;
  readonly onConfirm: () => void;
}): React.JSX.Element {
  const confirm = useInlineConfirm(props.onCancel);
  // Minted because several rows can hold a confirm at once.
  const questionId = useId();
  return (
    <div
      ref={confirm.ref}
      className="meridian-workflows-runs__confirm"
      role="group"
      aria-labelledby={questionId}
      onKeyDown={confirm.onKeyDown}
    >
      <span className="meridian-workflows-runs__confirm-ask">
        <span id={questionId} className="meridian-workflows-runs__confirm-question">
          Delete this run?
        </span>
        <span>
          {`${props.workflowName} · `}
          <DayClockFigure at={props.startedAt} nowMs={props.nowMs} locale={props.clockLocale} />
          {" · can't be undone"}
        </span>
      </span>
      <ActionButton disabled={props.isSent} onClick={props.onCancel}>
        Cancel
      </ActionButton>
      <RunControl
        label="Delete run"
        availability={{ kind: "allowed" }}
        act={props.act}
        className="meridian-action-button--destructive"
        onPress={props.onConfirm}
      />
    </div>
  );
}

// How long the run took, as the daemon sent it, or while it is going how long so far, which the app
// counts on the window's clock; nothing for a failed run parked on its failed step, which has
// neither ended nor kept going.
function rowDuration(run: WorkflowRunSummary, nowMs: number): readonly FigureSentencePart[] {
  if (run.durationMs !== undefined) {
    return [{ wire: formatUnitDuration(run.durationMs) }];
  }
  return isGoing(run.status) ? [runDurationWords(run.startedAt, nowMs)] : [];
}

/** Where a going run is: `4 of 9 · Review one PR`. */
function liveStepWords(
  liveStep: NonNullable<WorkflowRunSummary["liveStep"]>,
): readonly FigureSentencePart[] {
  return [
    { wire: formatCount(liveStep.index) },
    " of ",
    { wire: formatCount(liveStep.total) },
    ` · ${liveStep.nodeName}`,
  ];
}

/** The act state a sent delete holds its confirm in, from the send until the row goes. */
const DELETE_SENT: WorkflowCallState<unknown> = { kind: "sending" };
