import { AnswerFrame } from "#renderer/components/AnsweredOn/press.js";
import { useCallback, useContext, useEffect, useState } from "react";

import type { CardAccess } from "#renderer/components/AnsweredOn/reading.js";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import { WORKFLOW_RUN_NOT_FOUND_CODE } from "@ai-sidekicks/contracts/workflow/run/failures";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useWorkflowCommandTarget } from "#renderer/features/workflows/hooks/useWorkflowCommandTarget.js";
import { useRunRead } from "#renderer/features/workflows/hooks/useRunRead.js";
import { useWorkflowCommandTargets } from "#renderer/features/workflows/hooks/useWorkflowCommandTargets.js";
import type { WorkflowReadSources } from "#renderer/features/workflows/reading.js";
import { currentStep, isPersonWaitCause, latestStepWith } from "../../steps.js";
import { stepKeyText, type StepAddress } from "../step/address.js";
import type { HeldStepAnswer } from "../step/held-answer.js";
import { recordReadFailure } from "../read-failure.js";
import { useRunDocument, type RunDocumentHold } from "./useRunDocument.js";

/** Everything one run's page draws, and the acts on what it shows. */
export interface RunPageHold {
  readonly access: CardAccess;
  readonly runState: PushDrivenReadState<WorkflowRunReadResponse>;
  /** The daemon has no run by this id, so the screen is leaving for the runs list. */
  readonly isRunMissing: boolean;
  readonly readRunAgain: () => void;
  readonly document: RunDocumentHold;
  /** The node whose step the panel shows, or `undefined` while the panel is closed. */
  readonly selectedNodeId: string | undefined;
  /** A specific pass being inspected. Picking the node again follows its latest pass. */
  readonly selectedExecution: number | undefined;
  readonly selectNode: (nodeId: string | undefined, executionIndex?: number) => void;
  /** A step on this run takes the answer shortcut ahead of a shared chain question. */
  readonly hasLocalQuestion: boolean;
  /** The answers this sitting gave, by step. */
  readonly answers: ReadonlyMap<string, HeldStepAnswer>;
  /**
   * Keep the panel on a step a person just answered, and the answer, which its receipt reads,
   * until the run reads back answered.
   */
  readonly holdAnswered: (step: StepAddress, answer: HeldStepAnswer) => void;
}

/**
 * One run's page: its record, kept current by the frames that name it; the version it pinned;
 * which step the panel shows; and the answers given. A run waiting on a person opens with
 * the panel on the step that waits. A failed or stopped run opens on the step that failed or
 * stopped. A missing run is reported once so the screen can open the list with its one line.
 */
export function useRunPage(options: {
  readonly sources: WorkflowReadSources;
  readonly workflowRunId: string;
  readonly onRunMissing: () => void;
  readonly onShowGraph: () => void;
  readonly onAnswered: () => void;
}): RunPageHold {
  const { sources, workflowRunId, onRunMissing, onAnswered } = options;
  const {
    retry: readRunAgain,
    state: runState,
    access,
  } = useRunRead(
    { ...sources, answerFrame: useContext(AnswerFrame) },
    heldIdAsWireId<WorkflowRunId>(workflowRunId),
  );
  const run = runState.kind === "loaded" ? runState.value : undefined;
  const document = useRunDocument(
    sources.bridge,
    run?.definitionId,
    run?.workflowVersionId,
    run?.steps,
  );
  // `undefined` until a person picks or closes, so the page opens on its default.
  const [picked, setPicked] = useState<{
    readonly nodeId: string | undefined;
    readonly executionIndex: number | undefined;
  }>();
  // The step the page opened on, kept once the run is first read: a wait answered elsewhere
  // leaves the panel on its receipt rather than closing it.
  const [opened, setOpened] = useState<{ readonly nodeId: string | undefined } | undefined>();
  useEffect(() => {
    if (run !== undefined && opened === undefined) {
      setOpened({ nodeId: openingNode(run) });
    }
  }, [run, opened]);
  const [answers, setAnswers] = useState<ReadonlyMap<string, HeldStepAnswer>>(() => new Map());

  const isMissing =
    runState.kind === "failed" && runState.refusal.code === WORKFLOW_RUN_NOT_FOUND_CODE;
  useEffect(() => {
    if (isMissing) {
      onRunMissing();
    }
  }, [isMissing, onRunMissing]);
  // The failed line names no cause, so the cause goes to diagnostics, once per refusal.
  const failedRefusal = runState.kind === "failed" ? runState.refusal : undefined;
  useEffect(() => {
    if (failedRefusal !== undefined) {
      recordReadFailure(failedRefusal);
    }
  }, [failedRefusal]);

  const ownerDocument = useOwnerWindow().document;
  const { answerThisRun } = useWorkflowCommandTargets();
  const selectNode = useCallback(
    (nodeId: string | undefined, executionIndex?: number) => {
      answerThisRun.cancelPending(ownerDocument);
      setPicked({ nodeId, executionIndex });
    },
    [answerThisRun, ownerDocument],
  );
  // `Answer this run` with no answer on screen opens the panel on the step waiting on a person,
  // and the press goes on to that step's answer once it is offered.
  const waiting = personWaitStep(run);
  const subject = waiting === undefined ? undefined : stepKeyText(waiting);
  useWorkflowCommandTarget(
    answerThisRun,
    {
      subject,
      unavailable: () =>
        run === undefined
          ? "Still reading this run."
          : waiting?.waitCause === "chain"
            ? "Answer on the first run in this chain."
            : subject === undefined || answers.has(subject)
              ? "This run is not waiting on you."
              : undefined,
      take: () => {
        if (!access.current()) {
          answerThisRun.cancelPending(ownerDocument);
          return;
        }
        if (waiting !== undefined) {
          options.onShowGraph();
          setPicked({ nodeId: waiting.nodeId, executionIndex: waiting.executionIndex });
        }
      },
    },
    "fallback",
    access.notice === undefined,
  );
  const holdAnswered = useCallback(
    (step: StepAddress, answer: HeldStepAnswer) => {
      setAnswers((held) => new Map(held).set(stepKeyText(step), answer));
      // Held on the answered step: once it stops waiting, the default would close the panel.
      setPicked({ nodeId: step.nodeId, executionIndex: step.executionIndex });
      onAnswered();
    },
    [onAnswered],
  );
  return {
    access,
    runState,
    isRunMissing: isMissing,
    readRunAgain,
    document,
    selectedNodeId: (picked ?? opened ?? { nodeId: openingNode(run) }).nodeId,
    selectedExecution: picked?.executionIndex,
    selectNode,
    hasLocalQuestion: waiting !== undefined && waiting.waitCause !== "chain",
    answers,
    holdAnswered,
  };
}

/** The node the panel opens on, where a step needs an answer, a fix or a restart. */
function openingNode(run: WorkflowRunReadResponse | undefined): string | undefined {
  return run?.status === "failed" || run?.status === "stopped"
    ? latestStepWith(run.steps, run.status)?.nodeId
    : personWaitStep(run)?.nodeId;
}

function personWaitStep(run: WorkflowRunReadResponse | undefined): WorkflowStep | undefined {
  const live = run === undefined ? undefined : currentStep(run);
  return isPersonWaitCause(live?.waitCause) ? live : undefined;
}
