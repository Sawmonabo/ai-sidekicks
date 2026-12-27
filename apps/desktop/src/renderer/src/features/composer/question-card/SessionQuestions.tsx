import { createContext, useContext } from "react";
import type { QuestionListResponse, QuestionReceipt } from "@ai-sidekicks/contracts/question";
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
import { PushDrivenRead, type PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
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
  readonly bridge: PlatformBridge;
  readonly state: PushDrivenReadState<QuestionListResponse>;
  readonly refresh: () => void;
  readonly retry: () => void;
}

const Questions = createContext<QuestionReading | undefined>(undefined);

/** A waiting question owns the navigation keys until its card closes. */
export function useHasWaitingQuestion(): boolean {
  const state = useContext(Questions)?.state;
  return (
    state?.kind === "loaded" && state.value.questions.some((question) => question.isAgentWaiting)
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
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    sessionStore ?? bridge,
    sessionId,
    () => {
      if (sessionStore === undefined || sessionId === undefined) return undefined;
      return new PushDrivenRead<QuestionListResponse>({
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
              "agent.queueItem.superseded",
            ],
            refresh,
          ),
      });
    },
  );
  return (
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
                state,
                refresh: () => read.refresh("terminal-event"),
                retry: () => read.refresh("user-request"),
              }
        }
      >
        <QueuedQuestionsProvider
          bridge={bridge}
          sessionStore={sessionStore}
          questions={state.kind === "loaded" ? state.value.questions : []}
        >
          {props.children}
        </QueuedQuestionsProvider>
      </Questions>
    </ApprovalProvider>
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
  const pending =
    state?.kind === "loaded"
      ? state.value.questions.filter((question) => question.isAgentWaiting)
      : [];
  const receipt = state?.kind === "loaded" ? state.value.receipt : undefined;
  useDismissCompletionOnCard(...pending.map((asked) => asked.questionId));
  return (
    <>
      <PendingApprovals mayFocus={props.mayFocusApproval} />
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
                  <WorkflowSession
                    question={{ kind: "form", step: asked.formStep, onAnswered: reading.refresh }}
                  />
                </section>
              );
            }
            return (
              <SessionQuestionCard
                key={asked.questionId}
                asked={asked}
                resolveQuestion={async (request) => {
                  const reply = await callDaemon(reading.bridge, "question.resolve", request);
                  if (reply.status === "served") reading.refresh();
                  return reply;
                }}
              />
            );
          })}
      {hasApprovals ||
      pending.length !== 0 ||
      receipt === undefined ||
      reading === undefined ? null : receipt.kind === "chain" ? (
        WorkflowSession === undefined ? null : (
          <WorkflowSession question={{ ...receipt, onAnswered: reading.refresh }} />
        )
      ) : (
        <WaitReceipt receipt={receipt} />
      )}
    </>
  );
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
