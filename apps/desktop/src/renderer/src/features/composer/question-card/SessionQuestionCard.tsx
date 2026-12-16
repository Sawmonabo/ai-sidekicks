import type { QuestionAskedPayload } from "@ai-sidekicks/contracts/question";
import { useQuestionAnswer, type ResolveQuestionCall } from "./hooks/useQuestionAnswer.js";
import { QuestionCard } from "./QuestionCard.js";

/** A held question sends one reply for the record, or closes a tool form unanswered. */
export function SessionQuestionCard(props: {
  readonly asked: QuestionAskedPayload;
  readonly resolveQuestion: ResolveQuestionCall;
}): React.JSX.Element {
  const { asked } = props;
  const answer = useQuestionAnswer(asked.questionId, props.resolveQuestion);
  return (
    <QuestionCard
      question={{ questionId: asked.questionId, runId: asked.runId }}
      questions={asked.questions}
      delivery={answer.delivery}
      onAnswer={answer.answer}
      onClose={asked.isToolServerForm === true ? answer.close : undefined}
      isWaitingForRun={asked.state === "waitingForRun"}
    />
  );
}
