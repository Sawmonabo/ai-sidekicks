import { AnswerAccess } from "#renderer/services/daemon/answers/reading.js";
import { useContext, useId } from "react";
import { useDeviceName } from "#renderer/services/daemon/hooks/useDeviceList.js";
import { AnsweredOn } from "#renderer/components/AnsweredOn/AnsweredOn.js";
import { AnsweringCard } from "#renderer/services/daemon/answers/press.js";
import { useWorkflowAnswer } from "#renderer/features/workflows/hooks/useWorkflowAnswer.js";
import { stepKeyText } from "../address.js";

import type { WorkflowNodeKindId } from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

import { FigureSentence } from "#renderer/components/FigureSentence/FigureSentence.js";
import { WAIT_CAUSE_WORDS } from "#renderer/features/workflows/words.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { DayClockFigure } from "#renderer/components/DayClockFigure/DayClockFigure.js";
import type { HeldStepAnswer } from "../held-answer.js";
import { chainRunsWords } from "../../header-lines.js";
import { useStepAnswer } from "../hooks/useStepAnswer.js";
import { ApprovalAnswer } from "../../components/ApprovalAnswer.js";
import { ReplyAnswer } from "../../components/ReplyAnswer.js";
import { OpenInReview, type ReviewOpener } from "../../components/OpenInReview.js";
import { StepForm } from "./StepForm.js";

/** What the blocker over a step's data is drawn from, and where an answer goes. */
export interface StepBlockerProps {
  readonly run: WorkflowRunReadResponse;
  readonly step: WorkflowStep;
  /**
   * The step's node's kind, once the run's version is read; it says whether the step waited on a
   * person.
   */
  readonly nodeKind: WorkflowNodeKindId | undefined;
  /** The instant a receipt's day is counted from. */
  readonly nowMs: number;
  /** The answer this sitting gave the step, held until the run reads back answered. */
  readonly answer: HeldStepAnswer | undefined;
  readonly bridge: PlatformBridge;
  /** Called with the answer once the daemon has taken it. */
  readonly onAnswered: (answer: HeldStepAnswer) => void;
  readonly onOpenReview: ReviewOpener;
}

/**
 * What stands above a step's data where it waits on a person: the way to answer it, or the
 * receipt an answer left, read from the daemon's record of the answer so it survives a reload,
 * which has no way back. A step that waits on nobody draws nothing here.
 */
export function StepBlocker(props: StepBlockerProps): React.JSX.Element | null {
  const { step } = props;
  const wait = useContext(AnswerAccess)?.approvalWait;
  const { press, elsewhere } = useWorkflowAnswer(
    step.workflowRunId + "/" + stepKeyText(step),
    step.status === "waiting" &&
      ((step.waitCause === "approval" && !wait) ||
        step.waitCause === "form" ||
        (step.waitCause === "reply" && step.question !== undefined)),
    step.resolution?.deviceId,
  );
  const deviceName = useDeviceName(elsewhere);
  if (wait && !props.answer && step.status === "waiting" && step.waitCause === "approval")
    return (
      <p className="meridian-workflow-run__eyebrow meridian-workflow-run__eyebrow--attention">
        {wait}
      </p>
    );
  const content = (
    <AnsweringCard value={press}>
      <StepContent {...props} />
    </AnsweringCard>
  );
  return elsewhere ? <AnsweredOn name={deviceName}>{content}</AnsweredOn> : content;
}

function StepContent(props: StepBlockerProps): React.JSX.Element | null {
  const { run, step } = props;
  const clockLocale = useClockLocale();
  const promptId = useId();
  const { reviewPause } = step;
  const { receipt, isWindowClock, holdDaemonAnswer } = useStepAnswer(
    step,
    props.nodeKind,
    props.answer,
    props.onAnswered,
  );
  if (receipt !== undefined) {
    return (
      <p className="meridian-workflow-step__receipt">
        {receipt.words}{" "}
        <DayClockFigure
          at={receipt.at}
          nowMs={props.nowMs}
          locale={clockLocale}
          isWindowClock={isWindowClock}
        />
      </p>
    );
  }
  if (step.status !== "waiting") {
    return null;
  }
  switch (step.waitCause) {
    case "approval":
      return (
        <div className="meridian-workflow-step__approval" role="group" aria-labelledby={promptId}>
          <span className="meridian-workflow-run__eyebrow meridian-workflow-run__eyebrow--attention">
            Waiting for you · {step.approvalPurpose}
          </span>
          <p className="meridian-workflow-step__prompt" id={promptId}>
            {step.prompt}
          </p>
          <ApprovalAnswer step={step} bridge={props.bridge} onAnswered={holdDaemonAnswer} />
          {reviewPause === undefined ? null : (
            <OpenInReview
              snapshots={reviewPause}
              pressedControl="step-open-review"
              onOpenReview={props.onOpenReview}
            />
          )}
        </div>
      );
    case "form":
      return (
        <StepForm
          bridge={props.bridge}
          stepKey={{
            workflowRunId: step.workflowRunId,
            nodeId: step.nodeId,
            attempt: step.attempt,
            executionIndex: step.executionIndex,
          }}
          onAnswered={holdDaemonAnswer}
        />
      );
    case "reply":
      return step.question === undefined ? null : (
        <ReplyAnswer
          step={step}
          question={step.question}
          bridge={props.bridge}
          onAnswered={props.onAnswered}
        />
      );
    case "chain":
      // The chain's question is answered on its first run's page; a held step only says so.
      return run.chainRoot === undefined ? null : (
        <p className="meridian-workflow-step__note">
          <FigureSentence
            parts={[
              `${WAIT_CAUSE_WORDS.chain.toLowerCase()} · `,
              ...chainRunsWords(run.chainRoot.runCount),
            ]}
          />
        </p>
      );
    case "timer":
    case "account":
    case undefined:
      return null;
  }
}
