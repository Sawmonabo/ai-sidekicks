import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { createContext, useContext } from "react";
import type {
  AnswerCard,
  QuestionAskedPayload,
  QuestionListResponse,
  QuestionReceipt,
} from "@ai-sidekicks/contracts/question";
import { useDeviceName } from "#renderer/services/daemon/hooks/useDeviceList.js";
import { AnsweredOn } from "#renderer/components/AnsweredOn/AnsweredOn.js";
import {
  AnswerAccess,
  cardRead,
  type CardAccess,
} from "#renderer/services/daemon/answers/reading.js";
import { useCardReading } from "#renderer/services/daemon/answers/hooks/useCardReading.js";
import { AnswerFrame, AnsweringCard } from "#renderer/services/daemon/answers/press.js";
import { useDisplayedCards } from "../hooks/useDisplayedCards.js";
import { ComposerAnswers } from "../card-answers.js";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { DayClockFigure } from "#renderer/components/DayClockFigure/DayClockFigure.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { useDismissCompletionOnCard } from "#renderer/hooks/useComposerControls.js";
import { workflowSession } from "#renderer/registries/workflows.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import {
  ApprovalProvider,
  PendingApprovals,
  useHasPendingApprovals,
} from "../approval/components/PendingApprovals.js";
import { SessionQuestionCard } from "./SessionQuestionCard.js";
import { QueuedQuestionsProvider } from "./QueuedQuestions.js";
import { QuestionHeader } from "./QuestionHeader.js";

interface QuestionReading {
  readonly access: CardAccess;
  readonly bridge: PlatformBridge;
  readonly state: PushDrivenReadState<QuestionListResponse>;
  readonly refresh: () => void;
  readonly retry: () => void;
}

const Questions = createContext<QuestionReading | undefined>(undefined);

/** A waiting question owns the navigation keys until its card closes. */
export function useHasWaitingQuestion(): boolean {
  const reading = useContext(Questions);
  const state = reading?.state;
  return (
    !reading?.access.notice &&
    state?.kind === "loaded" &&
    state.value.questions.some((question) => question.isAgentWaiting)
  );
}

/** Share a durable reading between transcript and composer, including cards older than the window. */
export function QuestionProvider(props: {
  readonly bridge: PlatformBridge;
  readonly frameStore: WindowStore;
  readonly sessionStore: SessionStore | undefined;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const { bridge, sessionStore } = props;
  const sessionId =
    sessionStore === undefined ? undefined : heldIdAsWireId<SessionId>(sessionStore.sessionId);
  const clock = useClock();
  const { read } = useWindowTriggeredRead(
    bridge.transportReconnect,
    sessionStore ?? bridge,
    sessionId,
    () => {
      if (sessionStore === undefined || sessionId === undefined) return undefined;
      return cardRead<QuestionListResponse>(bridge, {
        clock,
        origin: "session-questions",
        shouldRetryFailedReads: true,
        read: async (signal) =>
          unwrapDaemonReply(await callDaemon(bridge, "question.list", { sessionId }, { signal })),
        subscribe: (refresh) =>
          subscribeToSessionEventKinds(
            sessionStore,
            [
              "question.asked",
              "question.opened",
              "question.canceled",
              "question.wait.settled",
              "user.message.sent",
              "workflow.gate.resolved",
              "approval.requested",
              "agent.queueItem.admitted",
              "agent.queueItem.canceled",
              "agent.queueItem.handedBack",
              "agent.queueItem.superseded",
            ],
            refresh,
          ),
      });
    },
  );
  const { state, access } = useCardReading(bridge, props.frameStore, read);
  return (
    <AnswerFrame value={props.frameStore}>
      <ApprovalProvider
        bridge={bridge}
        frameStore={props.frameStore}
        sessionStore={sessionStore}
        sessionId={sessionId}
      >
        <Questions
          value={
            read === undefined
              ? undefined
              : {
                  bridge,
                  access,
                  state,
                  refresh: () => read.refresh("terminal-event"),
                  retry: () => read.refresh("user-request"),
                }
          }
        >
          <QueuedQuestionsProvider
            access={access}
            bridge={bridge}
            sessionStore={sessionStore}
            questions={state.kind === "loaded" ? state.value.questions : []}
          >
            {props.children}
          </QueuedQuestionsProvider>
        </Questions>
      </ApprovalProvider>
    </AnswerFrame>
  );
}

/** Open session cards stay above the message box while a workflow or a sidekick waits. */
export function SessionPrompts(
  props: {
    readonly mayFocusApproval?: () => boolean;
  } = {},
): React.JSX.Element {
  const reading = useContext(Questions);
  const hasApprovals = useHasPendingApprovals();
  const WorkflowSession = workflowSession.renderer();
  const state = reading?.state;
  const questions = state?.kind === "loaded" ? state.value.questions : undefined;
  const pending = questions?.filter((question) => question.isAgentWaiting) ?? [];
  // Waiting cards, the queued answer and transcript rows share one access reading.
  const notice = questions?.length ? reading?.access.notice : undefined;
  useAnnounceWhenChanged(questions ? (notice ?? null) : undefined, "polite", {
    isReadSettlement: true,
  });
  const receipt = state?.kind === "loaded" ? state.value.receipt : undefined;
  const { screen, receipt: answer } = useDisplayedCards("question", pending.map(questionCard));
  const approval = useContext(ComposerAnswers)?.receipts.approval;
  const answeredElsewhere =
    answer?.deviceId && !pending.some((asked) => questionCard(asked).id === answer.card.id)
      ? answer.deviceId
      : undefined;
  const deviceName = useDeviceName(answeredElsewhere);
  const waitReplaced =
    answeredElsewhere &&
    receipt?.kind === "wait" &&
    answer?.card.kind === "wait" &&
    answer.card.id === receipt.waitId;
  const chainReplaced = receipt?.kind === "chain" && approval?.chainRunId === receipt.workflowRunId;
  const workflowReceipt =
    hasApprovals ||
    pending.length !== 0 ||
    receipt === undefined ||
    reading === undefined ? null : receipt.kind === "wait" ? (
      <WaitReceipt receipt={receipt} />
    ) : WorkflowSession === undefined ? null : (
      <WorkflowSession question={{ ...receipt, onAnswered: reading.refresh }} />
    );
  useDismissCompletionOnCard(...pending.map((asked) => asked.questionId));
  return (
    <>
      <PendingApprovals
        mayFocus={props.mayFocusApproval}
        fallback={chainReplaced ? workflowReceipt : null}
      />
      {answeredElsewhere && (
        <AnsweredOn name={deviceName}>{waitReplaced ? workflowReceipt : null}</AnsweredOn>
      )}
      {state?.kind === "failed" ? (
        <InlineRefusal
          code={state.refusal.code}
          detail={refusedActWords("load questions", state.refusal)}
          attempt={state.refusal}
          isQuiet
          onTryAgain={state.retryStanding === "spent" ? reading?.retry : undefined}
        />
      ) : null}
      {reading === undefined
        ? null
        : pending.map((asked) => {
            const press = () => screen?.press(questionCard(asked));
            if (
              asked.waitId !== undefined &&
              asked.formStep !== undefined &&
              WorkflowSession !== undefined
            ) {
              return (
                <section
                  key={asked.questionId}
                  className="meridian-composer-prompt meridian-input-ask"
                >
                  <QuestionHeader header={asked.questions[0].header} />
                  <AnswerAccess value={reading.access}>
                    <AnsweringCard value={press}>
                      <WorkflowSession
                        question={{
                          kind: "form",
                          step: asked.formStep,
                          onAnswered: reading.refresh,
                        }}
                      />
                    </AnsweringCard>
                  </AnswerAccess>
                </section>
              );
            }
            return (
              <SessionQuestionCard
                key={asked.questionId}
                asked={asked}
                access={reading.access}
                resolveQuestion={async (request) => {
                  const submitted = callDaemon(reading.bridge, "question.resolve", request);
                  const reply = await (press()?.track(submitted) ?? submitted);
                  reading.refresh();
                  return reply;
                }}
              />
            );
          })}
      {!waitReplaced && !chainReplaced && workflowReceipt}
    </>
  );
}

function questionCard(asked: QuestionAskedPayload): AnswerCard {
  return asked.waitId === undefined
    ? { kind: "question", id: asked.questionId }
    : { kind: "wait", id: asked.waitId };
}

function WaitReceipt({
  receipt,
}: {
  readonly receipt: Extract<QuestionReceipt, { kind: "wait" }>;
}): React.JSX.Element {
  const clock = useClock();
  const locale = useClockLocale();
  const when = { answered: "Answered", timedOut: "Timed out", ended: "Run ended" };
  return (
    <p className="meridian-input-ask__heading meridian-input-ask__receipt">
      {when[receipt.outcome]} at{" "}
      <DayClockFigure at={receipt.at} nowMs={clock.now()} locale={locale} />
    </p>
  );
}
