// A number question's field: the platform's own number field, bounded and stepped as the question
// says, with its unit inside. Text the field cannot read as a number is refused under it and
// leaves the question unanswered, so nothing is sent. A component because the label-to-field id
// comes from a hook.

import { useId, useState } from "react";

import type { QuestionPrompt } from "@ai-sidekicks/contracts/question";

/** What the card hands one number question's field. */
export interface NumberAnswerFieldProps {
  readonly prompt: QuestionPrompt;
  readonly attempts: number;
  /** The number the card holds for this question, empty while the field holds none it reads. */
  readonly draft: string;
  readonly onDraftChange: (draft: string) => void;
}

/** The number field under a number question, named by the question for screen readers. */
export function NumberAnswerField(props: NumberAnswerFieldProps): React.JSX.Element {
  const { prompt } = props;
  // Minted per mount, as the typed field's is: one question can be drawn in two panes.
  const fieldId = useId();
  const issueId = `${fieldId}-issue`;
  // The platform's field gives an empty value for text it cannot read and says so on each input,
  // which a change of value alone would miss.
  const [isUnreadable, setIsUnreadable] = useState(false);
  // Only an edit of this field masks its warning. Blur ends the edit, and another
  // submit shows every invalid field again, including the one that kept focus.
  const [editingSince, setEditingSince] = useState<number | undefined>(props.attempts);
  const integer = prompt.kind === "integer";
  const issue = isUnreadable
    ? "That is not a number."
    : integer && !Number.isInteger(Number(props.draft))
      ? "That is not a whole number"
      : prompt.required === true && props.draft === "" && props.attempts > 0
        ? "Fill in this field"
        : undefined;
  // Bad input leaves the answer empty, so there may be no enabled submit button to press.
  const showIssue =
    issue !== undefined && ((!integer && isUnreadable) || editingSince !== props.attempts);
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
          value={props.draft}
          data-number-issue={issue}
          aria-invalid={showIssue ? true : undefined}
          aria-describedby={showIssue ? issueId : undefined}
          onBlur={() => setEditingSince(undefined)}
          onFocus={() => setEditingSince(props.attempts)}
          onInput={(event) => {
            const unreadable = event.currentTarget.validity.badInput;
            if (unreadable) setEditingSince(props.attempts);
            setIsUnreadable(unreadable);
          }}
          onChange={(event) => {
            setEditingSince(props.attempts);
            props.onDraftChange(event.currentTarget.value);
          }}
        />
        {prompt.unit === undefined ? null : (
          <span className="meridian-input-ask__unit">{prompt.unit}</span>
        )}
      </span>
      {showIssue ? (
        <p id={issueId} className="meridian-input-ask__issue">
          {issue}
        </p>
      ) : null}
    </div>
  );
}
