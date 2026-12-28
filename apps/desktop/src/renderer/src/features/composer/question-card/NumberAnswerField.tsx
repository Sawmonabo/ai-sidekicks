// A number question's field: the platform's own number field, bounded and stepped as the question
// says, with its unit inside. Text the field cannot read as a number is refused under it and
// leaves the question unanswered, so nothing is sent. A component because the label-to-field id
// comes from a hook.

import { useId, useState } from "react";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import type { QuestionDraft } from "./hooks/useQuestionDrafts.js";
import type { QuestionPrompt } from "@ai-sidekicks/contracts/question";

/** What the card hands one number question's field. */
export interface NumberAnswerFieldProps {
  readonly prompt: QuestionPrompt;
  readonly attempts: number;
  readonly draft: QuestionDraft;
  readonly issue: string | undefined;
  readonly onDraftChange: (draft: string, unreadable: boolean) => void;
}

/** The number field under a number question, named by the question for screen readers. */
export function NumberAnswerField(props: NumberAnswerFieldProps): React.JSX.Element {
  const { prompt, draft, issue } = props;
  // Minted per mount, as the typed field's is: one question can be drawn in two panes.
  const fieldId = useId();
  const issueId = `${fieldId}-issue`;
  // Only an edit of this field masks its warning. Blur ends the edit, and another
  // submit shows every invalid field again, including the one that kept focus.
  const [editingSince, setEditingSince] = useState<number | undefined>(props.attempts);
  const integer = prompt.kind === "integer";
  const showIssue =
    issue !== undefined &&
    (draft.unreadableNumber ||
      (editingSince !== props.attempts && (draft.typedText !== "" || props.attempts > 0)));
  function edit(input: HTMLInputElement): void {
    setEditingSince(props.attempts);
    props.onDraftChange(input.value, input.validity.badInput);
  }
  return (
    <div className="meridian-input-ask__number meridian-form__field">
      <label htmlFor={fieldId} className="meridian-visually-hidden">
        {prompt.text}
      </label>
      <span className="meridian-input-ask__number-box meridian-form__input">
        <input
          id={fieldId}
          className="meridian-input-ask__number-input"
          type="number"
          min={prompt.minimum}
          max={prompt.maximum}
          step={prompt.step ?? (integer ? 1 : "any")}
          value={draft.typedText}
          aria-invalid={showIssue ? true : undefined}
          aria-describedby={showIssue ? issueId : undefined}
          onBlur={() => setEditingSince(undefined)}
          onInput={(event) => {
            // The browser can change badInput without changing its empty value.
            if (event.currentTarget.value === draft.typedText) edit(event.currentTarget);
          }}
          onChange={(event) => edit(event.currentTarget)}
        />
        {prompt.unit === undefined ? null : (
          <span className="meridian-input-ask__unit">{prompt.unit}</span>
        )}
      </span>
      {showIssue ? (
        <AnnouncedLine
          element="p"
          id={issueId}
          className="meridian-input-ask__issue"
          words={issue}
          politeness="assertive"
          attempt={props.attempts}
        />
      ) : null}
    </div>
  );
}
