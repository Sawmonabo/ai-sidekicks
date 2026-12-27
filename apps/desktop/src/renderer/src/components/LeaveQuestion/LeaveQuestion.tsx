import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import { StandingContent } from "../LiveAnnouncer/StandingContent.js";
import "./LeaveQuestion.css";

/** Name the edited fields before leaving either catalog's editor. */
export function LeaveQuestion(props: {
  readonly changes: readonly string[];
  readonly held: boolean;
  readonly busy: boolean;
  readonly onAnswer: (leave: boolean) => void;
  readonly onSave: () => void;
  readonly children?: React.ReactNode;
}): React.JSX.Element {
  const confirm = useInlineConfirm(() => {
    if (!props.busy) props.onAnswer(false);
  });
  return (
    <div
      className="meridian-leave-question"
      role="group"
      aria-label="Save changes before leaving?"
      {...confirm}
    >
      <strong>Save changes before leaving?</strong>
      <span>Changed: {props.changes.join(", ")}</span>
      <StandingContent>{props.children}</StandingContent>
      <div className="meridian-leave-question__choices">
        <button
          type="button"
          className="meridian-action-button meridian-action-button--compact meridian-action-button--raised"
          disabled={props.held}
          onClick={props.onSave}
        >
          Save
        </button>
        <button
          type="button"
          disabled={props.busy}
          className="meridian-clickable-word"
          onClick={() => props.onAnswer(true)}
        >
          Discard
        </button>
        <button
          type="button"
          disabled={props.busy}
          className="meridian-link-button"
          onClick={() => props.onAnswer(false)}
        >
          Keep editing
        </button>
      </div>
    </div>
  );
}
