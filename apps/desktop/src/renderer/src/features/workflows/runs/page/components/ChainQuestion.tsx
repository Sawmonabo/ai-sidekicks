import { useContext, useState } from "react";
import { AnswerAccess } from "#renderer/services/daemon/answers/reading.js";
import { useDeviceName } from "#renderer/services/daemon/hooks/useDeviceList.js";
import { AnsweredOn } from "#renderer/components/AnsweredOn/AnsweredOn.js";
import { AnsweringCard } from "#renderer/services/daemon/answers/press.js";
import {
  useSubmitAnswer,
  useWorkflowAnswer,
} from "#renderer/features/workflows/hooks/useWorkflowAnswer.js";

import type { ApprovalDecision } from "@ai-sidekicks/contracts/approval";
import type {
  WorkflowChainQuestion,
  WorkflowChainRoot,
} from "@ai-sidekicks/contracts/workflow/run/records";

import { WorkflowRefusal } from "#renderer/features/workflows/components/WorkflowRefusal.js";
import { formatCount, formatDayClock } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { useWorkflowCommandTarget } from "#renderer/features/workflows/hooks/useWorkflowCommandTarget.js";

import { useRunTimesNow } from "#renderer/features/workflows/hooks/useRunTimesNow.js";
import { ActionButton } from "#renderer/features/workflows/components/ActionButton.js";
import { DayClockFigure } from "#renderer/components/DayClockFigure/DayClockFigure.js";
import { WorkflowCommandTargetsContext } from "#renderer/features/workflows/command-target.js";
import { FigureSentence } from "#renderer/components/FigureSentence/FigureSentence.js";
import { CHAIN_QUESTION } from "#renderer/features/workflows/words.js";
import { WAITING_ON_YOU_WORDS } from "#renderer/lib/conversation-status.js";
import { joinFigureSentence, type FigureSentencePart } from "#renderer/lib/figure-sentence.js";
import { chainReceipt } from "../step/receipts.js";

/** The chain question's two answers, in the order they stand, and the approval each one is. */
const CHAIN_ANSWERS: readonly { readonly label: string; readonly decision: ApprovalDecision }[] = [
  { label: "Stop them all", decision: "rejected" },
  { label: "Keep going", decision: "approved" },
];

/**
 * The chain's question on its first run's page, under `Waiting on you`: `Keep going?` over the
 * first run's workflow, the chain's run count and the first run's start, with `Stop them all` and
 * `Keep going`, answered as the approval the engine raised on this run; `Keep going` is what
 * `Answer this run` presses. Once answered it is a one-line receipt with no way back, drawn at
 * once and then from the daemon's record.
 */
export function ChainQuestion(
  props: QuestionPlace & {
    readonly question: WorkflowChainQuestion;
    readonly chainRoot: WorkflowChainRoot;
    readonly bridge: PlatformBridge;
    /** Called once the daemon has taken the answer. */
    readonly onAnswered: () => void;
  },
): React.JSX.Element {
  const [receipt, setReceipt] = useState<AnsweredChainQuestion>();
  const answered = props.question.state === "answered" ? props.question : receipt;
  const wait = useContext(AnswerAccess)?.approvalWait;
  const { press, elsewhere } = useWorkflowAnswer(
    props.chainRoot.runId,
    answered === undefined && !wait,
    answered?.deviceId,
  );
  const deviceName = useDeviceName(elsewhere);
  if (answered !== undefined) {
    const content = (
      <p className="meridian-workflow-run__chain-receipt">
        <FigureSentence parts={chainReceipt(answered)} />
      </p>
    );
    return elsewhere ? <AnsweredOn name={deviceName}>{content}</AnsweredOn> : content;
  }
  if (wait)
    return (
      <p className="meridian-workflow-run__eyebrow meridian-workflow-run__eyebrow--attention">
        {wait}
      </p>
    );
  const prompt: ChainPrompt = {
    chainRoot: props.chainRoot,
    bridge: props.bridge,
    onAnswered(answer) {
      setReceipt(answer);
      props.onAnswered();
    },
  };
  return (
    <AnsweringCard value={press}>
      {props.isSession ? (
        <SessionChainQuestion {...prompt} />
      ) : (
        <OpenChainQuestion
          {...prompt}
          isSession={false}
          isMainAnswer={props.isMainAnswer === true}
          nowMs={props.nowMs}
        />
      )}
    </AnsweringCard>
  );
}

type QuestionPlace =
  | { readonly isSession: true }
  | {
      readonly isSession?: false;
      /** The run has no step of its own asking for the answer shortcut. */
      readonly isMainAnswer?: boolean;
      /** The day clock shared by the run's page. */
      readonly nowMs: number;
    };

type AnsweredChainQuestion = Extract<WorkflowChainQuestion, { state: "answered" }>;

interface ChainPrompt {
  readonly chainRoot: WorkflowChainRoot;
  readonly bridge: PlatformBridge;
  readonly onAnswered: (receipt: AnsweredChainQuestion) => void;
}

// Only the open session prompt names a day. Its receipt can precede the approval list refresh.
function SessionChainQuestion(props: ChainPrompt): React.JSX.Element {
  const nowMs = useRunTimesNow({
    drawn: [props.chainRoot],
    isTicking: false,
    namesDays: true,
    isPartOfDayShown: false,
  });
  return <OpenChainQuestion {...props} isSession isMainAnswer={false} nowMs={nowMs} />;
}

function OpenChainQuestion(
  props: ChainPrompt & {
    readonly isSession: boolean;
    readonly isMainAnswer: boolean;
    readonly nowMs: number;
  },
): React.JSX.Element {
  const { chainRoot, bridge } = props;
  const clockLocale = useClockLocale();
  const answer = useSubmitAnswer(
    (decision: ApprovalDecision) =>
      callDaemon(bridge, "workflow.gate.resolve", {
        workflowRunId: chainRoot.runId,
        decision,
      }),
    (resolved, decision) => {
      props.onAnswered({
        state: "answered",
        decision,
        runCount: chainRoot.runCount,
        answeredAt: resolved.decidedAt,
      });
    },
  );
  const commandTargets = useContext(WorkflowCommandTargetsContext);
  useWorkflowCommandTarget(
    commandTargets?.answerThisRun,
    {
      unavailable: () => undefined,
      take: () => {
        if (answer.state.kind === "idle" || answer.state.kind === "refused") {
          answer.take("approved");
        }
      },
    },
    "control",
    props.isMainAnswer && answer.notice === undefined,
  );
  const opening: readonly FigureSentencePart[] = [
    `${chainRoot.workflowName} ${props.isSession ? "has started" : "started"} `,
    { wire: formatCount(chainRoot.runCount) },
    props.isSession ? " runs from its " : " runs since ",
  ];
  // The group's accessible name spells the start out; on screen it is a figure that hovers.
  const start = `${joinFigureSentence(opening)}${formatDayClock(
    chainRoot.startedAt,
    props.nowMs,
    clockLocale,
  )}`;
  const ending = props.isSession ? ` start. ${CHAIN_QUESTION}` : null;
  const askName = ending === null ? `${CHAIN_QUESTION} ${start}` : `${start}${ending}`;
  return (
    <div className="meridian-workflow-run__chain-question" role="group" aria-label={askName}>
      {props.isSession ? null : (
        <span className="meridian-workflow-run__eyebrow meridian-workflow-run__eyebrow--attention">
          {WAITING_ON_YOU_WORDS}
        </span>
      )}
      <div className="meridian-workflow-run__chain-ask">
        {props.isSession ? null : (
          <p className="meridian-workflow-run__chain-ask-question">{CHAIN_QUESTION}</p>
        )}
        <p className="meridian-workflow-run__chain-sentence">
          <FigureSentence parts={opening} />
          <DayClockFigure at={chainRoot.startedAt} nowMs={props.nowMs} locale={clockLocale} />
          {ending}
        </p>
      </div>
      {answer.notice ? (
        <p>{answer.notice}</p>
      ) : (
        <div className="meridian-workflow-run__chain-answers">
          {CHAIN_ANSWERS.map(({ label, decision }) => (
            <ActionButton
              key={decision}
              tone={decision === "approved" ? "primary" : "outline"}
              disabled={answer.state.kind === "sending"}
              onClick={() => {
                answer.take(decision);
              }}
            >
              {label}
            </ActionButton>
          ))}
        </div>
      )}
      {!answer.notice && answer.state.kind === "refused" ? (
        <WorkflowRefusal action="answer the chain question" refusal={answer.state.refusal} />
      ) : null}
    </div>
  );
}
