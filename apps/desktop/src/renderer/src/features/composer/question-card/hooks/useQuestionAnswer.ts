// The answer a question card delivers, and where that delivery has got to.
//
// `question.resolve` takes every answer at once, one per question in the record's order, and
// the daemon refuses a list that leaves one out. The call is passed in, and its reply is held
// because ignoring it would show a refused answer as a success and leave the run blocked.

import { useRef, useState } from "react";

import type { CardAccess } from "#renderer/services/daemon/answers/reading.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type {
  QuestionClose,
  QuestionResolveRequest,
  QuestionResolveResponse,
} from "@ai-sidekicks/contracts/question";
import {
  UNSENT_ANSWER_DELIVERY,
  type AnswerDelivery,
} from "#renderer/store/session/events/question-reading.js";

/** The `question.resolve` call, supplied by the mount. */
export type ResolveQuestionCall = (
  request: QuestionResolveRequest,
) => Promise<DaemonReply<QuestionResolveResponse>>;

/** Where one question's answer has got to, and the call that dispatches one. */
export interface QuestionAnswerHandle {
  readonly delivery: AnswerDelivery;
  /** Deliver one answer per question, or do nothing while one is out or already taken. */
  readonly close: (close: QuestionClose) => void;
  readonly answer: (answers: NonNullable<QuestionResolveRequest["answers"]>) => void;
}

/**
 * Delivers a question record's answers and holds what the reply said. Single-flight: a press
 * while a call is out, or after the daemon took an answer, does nothing; a refusal leaves
 * the press live, since nothing reached the daemon.
 */
export function useQuestionAnswer(
  questionId: string,
  resolveQuestion: ResolveQuestionCall,
  access?: CardAccess,
): QuestionAnswerHandle {
  const [delivery, setDelivery] = useState<AnswerDelivery>(UNSENT_ANSWER_DELIVERY);
  const inFlight = useRef(false);
  const deliver = (request: QuestionResolveRequest): void => {
    if (inFlight.current || access?.current() === false) return;
    inFlight.current = true;
    setDelivery({ status: "delivering" });
    void resolveQuestion(request).then((reply) => {
      inFlight.current = reply.status === "served";
      setDelivery(
        reply.status === "served"
          ? { status: "accepted" }
          : { status: "refused", refusal: reply.refusal },
      );
    });
  };
  const id = heldIdAsWireId<QuestionResolveRequest["questionId"]>(questionId);
  return {
    delivery,
    answer: (answers) => deliver({ questionId: id, answers }),
    close: (close) => deliver({ questionId: id, close }),
  };
}
