// The composer's message line: the draft field with Send at its right end. The text is the draft
// store's: this line reads the session's draft key and writes every edit back, so a remount or a
// return to the session finds the text where it was left. Enter makes no newline here; sending,
// by Enter or by the press, is `SendButton.tsx`'s.

import { useCallback, useEffect, useRef } from "react";
import { wakeMarkdownWorker } from "#renderer/components/Markdown/worker/wake.js";
import { TextBox } from "#renderer/components/TextBox/TextBox.js";
import { subscribeToComposerFocus } from "../../focus-requests.js";
import { type SessionShape } from "@ai-sidekicks/contracts/session/methods";
import { type ComposerProps } from "#renderer/registries/composer/registry.js";
import { COMPOSER_DRAFT_MAX_ROWS } from "../../bounds.js";
import { useComposerDraftText } from "../../hooks/useComposerDraftText.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectSessionShape } from "#renderer/store/session/selectors.js";
import { DRAFT_LINE_CLASS_NAME, DRAFT_PLACEHOLDERS, isCaretFreeFor } from "../caret.js";
import { composerDraftKey } from "../draft-key.js";
import { leaveWaitingMessageEdit } from "../returned-words.js";

/** What the message line is handed: the composer's props and, for a measuring caller, its box. */
export interface DraftLineProps extends ComposerProps {
  /** The box the draft scrolls in, for the composer that measures what surrounds it. */
  readonly scrollerRef?: React.RefObject<HTMLDivElement | null>;
  /** Send, drawn at the line's right end. */
  readonly send: React.ReactNode;
}

/** The message line over the session's draft, with Send at its right end. */
export function DraftLine(props: DraftLineProps): React.JSX.Element {
  const shape = useSessionStore(props.sessionStore, selectSessionShape);
  return (
    <MessageLine
      {...props}
      draftKey={composerDraftKey(props.sessionStore.sessionId)}
      shape={shape}
    />
  );
}

/** The same input follows the picked draft and the session's line, with focus at entry. */
export function MessageLine(
  props: Pick<DraftLineProps, "draftStore" | "scrollerRef" | "send"> & {
    readonly sessionStore?: ComposerProps["sessionStore"];
    readonly draftKey: string;
    readonly shape: SessionShape | undefined;
  },
): React.JSX.Element {
  const { draftStore, draftKey, shape } = props;
  const { text } = useComposerDraftText(draftStore, draftKey);
  const onChange = useCallback(
    (event: React.ChangeEvent<HTMLTextAreaElement>) => {
      draftStore.write(draftKey, event.currentTarget.value);
    },
    [draftStore, draftKey],
  );
  const { sessionStore } = props;
  const onKeyDown = useCallback(
    (event: React.KeyboardEvent<HTMLTextAreaElement>) => {
      // A message on its way: its text and the reply's are parsed soon, so the parser starts now.
      wakeMarkdownWorker();
      if (event.key === "Enter" && !event.shiftKey) {
        event.preventDefault();
      }
      // Escape leaves an edit of a waiting message before anything below it on the ladder.
      if (
        event.key === "Escape" &&
        sessionStore !== undefined &&
        leaveWaitingMessageEdit(sessionStore, draftStore, draftKey)
      ) {
        event.preventDefault();
        event.stopPropagation();
      }
    },
    [sessionStore, draftStore, draftKey],
  );

  // Lets a view elsewhere in the window ask for the caret. The ask carries nothing, and one
  // arriving while no composer is mounted reaches nobody.
  const lineRef = useRef<HTMLTextAreaElement | null>(null);
  useEffect(
    () =>
      subscribeToComposerFocus(() => {
        lineRef.current?.focus();
      }),
    [],
  );
  // Entering the session puts the caret here, once: a session come back to has claimed it already.
  // Claimed at mount only, so a store handed to a line already drawn never pulls the caret
  // mid-session, and taken only while no field outside the composer takes typing, so a line
  // mounted again after its first mount failed leaves the caret with the shell that has it.
  const entryCaretAtMount = useRef(props.sessionStore?.entryCaret);
  const rowRef = useRef<HTMLDivElement | null>(null);
  useEffect(() => {
    const row = rowRef.current;
    if (entryCaretAtMount.current?.claim() !== false && row !== null && isCaretFreeFor(row)) {
      lineRef.current?.focus();
    }
  }, []);

  return (
    <div ref={rowRef} className="meridian-composer__send">
      <div className="meridian-composer__line-row">
        <TextBox
          fieldRef={lineRef}
          {...(props.scrollerRef === undefined ? {} : { scrollerRef: props.scrollerRef })}
          className={DRAFT_LINE_CLASS_NAME}
          aria-label="Message"
          {...(shape === undefined ? {} : { placeholder: DRAFT_PLACEHOLDERS[shape] })}
          value={text}
          rows={1}
          // Grow to the cap, then scroll inside the box so the transcript keeps its room.
          maxRows={COMPOSER_DRAFT_MAX_ROWS}
          onChange={onChange}
          onKeyDown={onKeyDown}
        />
        {props.send}
      </div>
    </div>
  );
}
