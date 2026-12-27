import { Dialog } from "@base-ui/react/dialog";
import { useRef, useState } from "react";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import { StandingContent } from "../LiveAnnouncer/StandingContent.js";
import { OverlayDialogPopup } from "../OverlayPopups/OverlayDialogPopup.js";
import "./LeaveQuestion.css";

/** An open question follows the editor across restarts, outside the inert frame when covered. */
export function LeaveQuestion(props: LeaveQuestionProps): React.JSX.Element {
  const keep = useRef<HTMLButtonElement>(null);
  const changes = `Changed: ${props.changes.join(", ")}`;
  const choices = (
    <div className="meridian-leave-question__choices">
      <button
        type="button"
        className="meridian-action-button meridian-action-button--compact meridian-action-button--raised"
        disabled={!props.hasServiceAnswered || props.held}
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
        ref={keep}
        type="button"
        disabled={props.busy}
        className="meridian-link-button"
        onClick={() => props.onAnswer(false)}
      >
        Keep editing
      </button>
    </div>
  );
  if (!props.hasServiceAnswered) {
    return (
      <Dialog.Root
        open
        onOpenChange={(open) => {
          if (!open && !props.busy) props.onAnswer(false);
        }}
      >
        <OverlayDialogPopup
          className="meridian-dialog meridian-leave-question__overlay"
          backdropClassName="meridian-dialog__backdrop meridian-leave-question__overlay"
          initialFocus={keep}
        >
          <Dialog.Title className="meridian-dialog__title">Discard unsaved changes?</Dialog.Title>
          <Dialog.Description className="meridian-dialog__description">
            {changes}
          </Dialog.Description>
          {choices}
        </OverlayDialogPopup>
      </Dialog.Root>
    );
  }
  return (
    <InlineQuestion held={props.held} busy={props.busy} onAnswer={props.onAnswer}>
      <strong>Save changes before leaving?</strong>
      <span>{changes}</span>
      <StandingContent>{props.children}</StandingContent>
      {choices}
    </InlineQuestion>
  );
}

interface LeaveQuestionProps {
  readonly hasServiceAnswered: boolean;
  readonly changes: readonly string[];
  readonly held: boolean;
  readonly busy: boolean;
  readonly onAnswer: (leave: boolean) => void;
  readonly onSave: () => void;
  readonly children?: React.ReactNode;
}

function InlineQuestion(
  props: Pick<LeaveQuestionProps, "held" | "busy" | "onAnswer" | "children">,
): React.JSX.Element {
  // Save may still be waiting for the library after a restart. Never default to Discard.
  const [focusKeep] = useState(props.held);
  const confirm = useInlineConfirm(
    () => {
      if (!props.busy) props.onAnswer(false);
    },
    focusKeep ? "last-button" : "first-button",
  );
  return (
    <div
      className="meridian-leave-question"
      role="group"
      aria-label="Save changes before leaving?"
      {...confirm}
    >
      {props.children}
    </div>
  );
}
