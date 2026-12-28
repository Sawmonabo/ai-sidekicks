import type { CardAccess } from "#renderer/services/daemon/answers/reading.js";
import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { createContext, useContext, useMemo, useRef, useState } from "react";

import type {
  QuestionAskedPayload,
  QuestionAnswer,
  QuestionId,
  QuestionPrompt,
} from "@ai-sidekicks/contracts/question";
import type { AgentQueueItemCreateRequest } from "@ai-sidekicks/contracts/run/queue";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { quantity } from "#renderer/lib/wire/figures.js";
import {
  quotedQuestion,
  UNSENT_ANSWER_DELIVERY,
} from "#renderer/store/session/events/question-reading.js";
import { ComposerSendRouter } from "../draft-line/send/router.js";
import { deliverMessage, instantOf } from "../draft-line/send/delivery.js";
import { sendCallsOver } from "../draft-line/send/dispatch.js";
import { QuestionCard, AnswerRows } from "./QuestionCard.js";

interface QueuedQuestions {
  readonly access: CardAccess;
  readonly pending: readonly QuestionAskedPayload[];
  readonly selected: QuestionAskedPayload | undefined;
  readonly isOpen: boolean;
  readonly setOpen: (open: boolean) => void;
  readonly select: (questionId: QuestionId) => void;
  readonly send: (asked: QuestionAskedPayload, answer: QuestionAnswer) => void;
}

const Questions = createContext<QueuedQuestions | undefined>(undefined);

/** A normal send carries the question and its id so admission settles the exact ask. */
export function answerRequest(
  asked: QuestionAskedPayload,
  request: AgentQueueItemCreateRequest,
  answer?: QuestionAnswer,
): AgentQueueItemCreateRequest {
  const quote = quotedQuestion(asked.questions[0].text);
  return {
    ...request,
    answersQuestionId: asked.questionId,
    ...(answer?.kind === "picked" ? { pickedLabels: answer.labels } : {}),
    content: request.content.startsWith(quote) ? request.content : quote + request.content,
  };
}

/** The ordinary composer answers its selected question. An edit keeps its own destination. */
export function useQuestionForMessage(): QuestionAskedPayload | undefined {
  return useContext(Questions)?.selected;
}

/** A send that answers a question stays in the draft while the ask is out of date. */
export function useQuestionAccess(): CardAccess | undefined {
  return useContext(Questions)?.access;
}

/** Non-waiting questions are answered through the session queue in press order. */
export function QueuedQuestionsProvider(props: {
  readonly access: CardAccess;
  readonly questions: readonly QuestionAskedPayload[];
  readonly bridge: PlatformBridge;
  readonly sessionStore: SessionStore | undefined;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const { sessionStore, bridge } = props;
  const locked = useConversationLock() !== undefined;
  const clock = useClock();
  const router = useMemo(() => new ComposerSendRouter({ calls: sendCallsOver(bridge) }), [bridge]);
  const [open, setOpen] = useState(false);
  const [target, select] = useState<QuestionId>();
  const inFlight = useRef(new Set<QuestionId>());
  const pending = props.questions.filter((asked) => !asked.isAgentWaiting);
  if (open && pending.length === 0) setOpen(false);
  const selected = pending.find((asked) => asked.questionId === target) ?? pending[0];
  const send = (asked: QuestionAskedPayload, answer: QuestionAnswer): void => {
    const id = asked.questionId;
    if (!props.access.current() || locked || sessionStore === undefined || inFlight.current.has(id))
      return;
    const message = router.resolveAsTyped(
      quotedQuestion(asked.questions[0].text) + answerText(answer),
      { kind: "session", sessionId: sessionStore.sessionId },
      {},
    );
    if (message.outcome === "refused") {
      sessionStore.composerRequests.postLateRefusal(message.refusal);
      return;
    }
    const request = answerRequest(asked, message.request, answer);
    const key = request.clientIdempotencyKey;
    inFlight.current.add(id);
    sessionStore.sentMessages.press({ key, content: request.content, sentAt: instantOf(clock) });
    void deliverMessage({
      sessionStore,
      clock,
      key,
      request,
      router,
      taken: { extras: {}, files: [], callFormByPick: new Map() },
      copies: [],
      staging: undefined,
      caret: undefined,
      providerName: () => undefined,
    }).finally(() => inFlight.current.delete(id));
  };
  return (
    <Questions
      value={{ access: props.access, pending, selected, isOpen: open, setOpen, select, send }}
    >
      {props.children}
    </Questions>
  );
}

/** The working line opens all unanswered pages without pausing the sidekick. */
export function QuestionCount(): React.JSX.Element | null {
  const questions = useContext(Questions);
  if (questions === undefined || questions.pending.length === 0) return null;
  return (
    <button
      type="button"
      className="meridian-clickable-word"
      aria-expanded={questions.isOpen}
      onClick={() => questions.setOpen(!questions.isOpen)}
    >
      {quantity(questions.pending.length, "question")}
    </button>
  );
}

/** An ordinary message answers the oldest open question unless a row was selected. */
export function QueuedAnswer(): React.JSX.Element | null {
  const questions = useContext(Questions);
  const [first, ...others] = questions?.pending ?? [];
  if (questions === undefined || first === undefined || questions.selected === undefined)
    return null;
  if (!questions.isOpen)
    return (
      <p className="meridian-input-ask__heading">
        Answering: {questions.selected.questions[0].text}
        {questions.access.notice && <span> {questions.access.notice}</span>}
      </p>
    );
  const pages: [QuestionPrompt, ...QuestionPrompt[]] = [
    first.questions[0],
    ...others.map((asked) => asked.questions[0]),
  ];
  return (
    <QuestionCard
      unavailable={questions.access.notice}
      question={{
        questionId: questions.pending.map((asked) => asked.questionId).join(","),
        runId: first.runId,
      }}
      questions={pages}
      delivery={UNSENT_ANSWER_DELIVERY}
      onDismiss={() => questions.setOpen(false)}
      onAnswer={(answers) => {
        questions.setOpen(false);
        questions.pending.forEach((asked, index) => {
          const answer = answers[index];
          if (answer !== undefined) questions.send(asked, answer);
        });
      }}
    />
  );
}

/** A transcript option sends immediately, without clearing a message being composed. */
export function QuestionOptions({
  asked,
  pickedLabels,
}: {
  readonly asked: QuestionAskedPayload;
  readonly pickedLabels: readonly string[] | undefined;
}): React.JSX.Element {
  const questions = useContext(Questions);
  const pending =
    questions?.pending.some((current) => current.questionId === asked.questionId) === true;
  const active = useConversationLock() === undefined && pending;
  const prompt = asked.questions[0];
  const unavailable = pending ? questions?.access.notice : undefined;
  return (
    <div className="meridian-input-ask__question">
      <p className="meridian-input-ask__prompt">{prompt.text}</p>
      {unavailable ? (
        <p>{unavailable}</p>
      ) : (
        <AnswerRows
          disabled={!active}
          several={prompt.severalAnswers}
          rows={prompt.options.map((option) => ({
            ...option,
            isPressed: pickedLabels?.includes(option.label) === true,
            press: () => questions?.send(asked, { kind: "picked", labels: [option.label] }),
          }))}
        />
      )}
      {!unavailable && active && questions?.selected?.questionId !== asked.questionId ? (
        <button
          type="button"
          className="meridian-clickable-word"
          onClick={() => questions?.select(asked.questionId)}
        >
          Answer
        </button>
      ) : null}
    </div>
  );
}

function answerText(answer: QuestionAnswer): string {
  switch (answer.kind) {
    case "picked":
      return (answer.text === undefined ? answer.labels : [...answer.labels, answer.text]).join(
        ", ",
      );
    case "typed":
      return answer.text;
    case "skipped":
      return "Skipped";
    case "path":
    case "secret":
      throw new Error("An answer sent as a message cannot carry a secret or path");
  }
}
