// The question card: an agent's question, in the composer where an approval sits.
//
// Draws every question of the record in order, each by the kind of answer it takes: a pick or a
// text question its option rows and a typed field (both providers always take typed text there),
// a number question the number field, a yes or no question two rows; a secret question draws one
// masked field instead. `Answer` stays closed until every question has an answer, then sends one
// per question in one call and hides the card, which draws again with its answers only if the
// answer is refused. The card never settles the question itself, and the browser checks none of
// its fields: what an answer may be is the daemon's to say.

import type {
  QuestionAskedPayload,
  QuestionPrompt,
  QuestionResolveRequest,
} from "@ai-sidekicks/contracts/question";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import {
  EMPTY_DRAFT,
  useQuestionDrafts,
  type QuestionDraft,
  type QuestionDraftsHandle,
} from "./hooks/useQuestionDrafts.js";
import { NumberAnswerField } from "./NumberAnswerField.js";
import { SecretAnswerField } from "./SecretAnswerField.js";
import { TypedAnswerField } from "./TypedAnswerField.js";
import type {
  AnswerDelivery,
  QuestionReading,
} from "#renderer/store/session/events/question-reading.js";

import "./QuestionCard.css";

/** What a mount hands the question card. */
export interface QuestionCardProps {
  readonly question: QuestionReading;
  /** Every question of the record, in its own order. */
  readonly questions: QuestionAskedPayload["questions"];
  /** Where the last dispatched answer has got to; held by the mount, which owns the wire call. */
  readonly delivery: AnswerDelivery;
  /** Deliver one answer per question, in the record's order. */
  readonly onAnswer: (answers: NonNullable<QuestionResolveRequest["answers"]>) => void;
}

/**
 * The question card: every question with its fields, and `Answer`. Hidden while an answer is on
 * its way or taken, with its drafts still held for a refused one.
 */
export function QuestionCard(props: QuestionCardProps): React.JSX.Element | null {
  const { delivery } = props;
  const questionDrafts = useQuestionDrafts(
    props.question.questionId,
    props.questions,
    delivery.status,
  );
  const { answers, drafts } = questionDrafts;
  if (delivery.status === "delivering" || delivery.status === "accepted") {
    return null;
  }
  return (
    <form
      className="meridian-input-ask"
      noValidate
      onSubmit={(event) => {
        event.preventDefault();
        // The condition the Answer button is closed on, so guard and affordance agree.
        if (answers !== undefined) {
          props.onAnswer(answers);
        }
      }}
    >
      {props.questions.map((prompt, index) => (
        // Keyed by record too, so a field's own state never crosses to another record.
        <section
          key={`${props.question.questionId}:${String(index)}`}
          className="meridian-input-ask__question"
        >
          {prompt.header === undefined ? null : (
            <span className="meridian-input-ask__header">{prompt.header}</span>
          )}
          <p className="meridian-input-ask__prompt">{prompt.text}</p>
          {prompt.heading === undefined ? null : (
            <p className="meridian-input-ask__heading">{prompt.heading}</p>
          )}
          <AnswerFields
            prompt={prompt}
            draft={drafts[index] ?? EMPTY_DRAFT}
            questionIndex={index}
            questionDrafts={questionDrafts}
          />
        </section>
      ))}
      <button
        type="submit"
        className="meridian-input-ask__send meridian-action-button"
        disabled={answers === undefined}
      >
        Answer
      </button>
      {delivery.status === "refused" ? <InlineRefusal {...delivery.refusal} /> : null}
    </form>
  );
}

/** What one question's answer fields are drawn from. */
interface AnswerFieldsProps {
  readonly prompt: QuestionPrompt;
  readonly draft: QuestionDraft;
  readonly questionIndex: number;
  readonly questionDrafts: QuestionDraftsHandle;
}

/** One question's answer fields, by the kind of answer the question takes. */
function AnswerFields(props: AnswerFieldsProps): React.JSX.Element {
  const { prompt, draft, questionIndex, questionDrafts } = props;
  const typeAnswer = (text: string): void => {
    questionDrafts.typeAnswer(questionIndex, text);
  };
  if (prompt.secret) {
    return (
      <SecretAnswerField
        questionText={prompt.text}
        value={draft.secretValue}
        onValueChange={(value) => {
          questionDrafts.enterSecret(questionIndex, value);
        }}
      />
    );
  }
  switch (prompt.kind) {
    case "choice":
    case "text":
      return (
        <>
          <AnswerRows
            rows={prompt.options.map((option) => ({
              label: option.label,
              description: option.description,
              isPressed: draft.pickedLabel === option.label,
              press: () => {
                questionDrafts.pickOption(questionIndex, option.label);
              },
            }))}
          />
          <TypedAnswerField draft={draft.typedText} onDraftChange={typeAnswer} />
        </>
      );
    case "number":
    case "integer":
      return (
        <NumberAnswerField prompt={prompt} draft={draft.typedText} onDraftChange={typeAnswer} />
      );
    case "flag":
      // A yes or no goes back as the typed `true` or `false` the daemon reads a flag from.
      return (
        <AnswerRows
          rows={FLAG_ROWS.map((row) => ({
            label: row.label,
            description: undefined,
            isPressed: draft.typedText === row.typedText,
            press: () => {
              typeAnswer(row.typedText);
            },
          }))}
        />
      );
  }
}

/** One row a question offers: its words, and the answer a press gives. */
interface AnswerRow {
  readonly label: string;
  readonly description: string | undefined;
  readonly isPressed: boolean;
  readonly press: () => void;
}

/** A question's rows, each pressed to make it the answer; nothing is drawn for none. */
function AnswerRows(props: { readonly rows: readonly AnswerRow[] }): React.JSX.Element | null {
  if (props.rows.length === 0) {
    return null;
  }
  return (
    <ul className="meridian-input-ask__options" aria-label="the answers this question offers">
      {props.rows.map((row) => (
        <li key={row.label}>
          <button
            type="button"
            className="meridian-input-ask__option meridian-action-button"
            aria-pressed={row.isPressed}
            onClick={row.press}
          >
            <span>{row.label}</span>
            {row.description === undefined ? null : (
              <span className="meridian-input-ask__option-description">{row.description}</span>
            )}
          </button>
        </li>
      ))}
    </ul>
  );
}

/** A yes or no question's two rows, and the typed text each answers with. */
const FLAG_ROWS = [
  { label: "Yes", typedText: "true" },
  { label: "No", typedText: "false" },
] as const;
