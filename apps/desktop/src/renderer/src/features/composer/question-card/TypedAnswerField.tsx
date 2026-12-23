// The typed answer a pick or a text question takes, whatever options the provider declared: both
// providers always accept typed text there. A component because the label-to-field id comes from
// a hook.

import { useId } from "react";

import { TextBox } from "#renderer/components/TextBox/TextBox.js";

/** What the card hands one question's typed field. */
export interface TypedAnswerFieldProps {
  /** An alternative to the offered rows starts as one row too. */
  readonly isAlternative: boolean;
  /** The typed text the card holds for this question. */
  readonly label: string;
  readonly placeholder: string | undefined;
  readonly draft: string;
  readonly onDraftChange: (draft: string) => void;
}

/** The free-text field under a question, labeled for screen readers. */
export function TypedAnswerField(props: TypedAnswerFieldProps): React.JSX.Element {
  // Minted per mount, never composed from the question: one question can be drawn in two
  // panes, and a shared `id` would make a label click focus the wrong field and leave the
  // other unlabeled to a screen reader.
  const fieldId = useId();
  return (
    <div className="meridian-input-ask__free-text meridian-form__field">
      <label htmlFor={fieldId} className="meridian-visually-hidden">
        {props.label}
      </label>
      <TextBox
        id={fieldId}
        className="meridian-input-ask__field meridian-form__input"
        fieldClassName="meridian-form__text-area"
        placeholder={props.placeholder ?? ""}
        value={props.draft}
        rows={props.isAlternative ? 1 : 2}
        onChange={(event) => {
          props.onDraftChange(event.target.value);
        }}
      />
    </div>
  );
}
