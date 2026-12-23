// The composer's message line: the draft field with Send at its right end. The text is the draft
// store's: this line reads the session's draft key and writes every edit back, so a remount or a
// return to the session finds the text where it was left.

import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useCallback, useEffect, useRef, useSyncExternalStore } from "react";
import { wakeMarkdownWorker } from "#renderer/components/Markdown/worker/wake.js";
import { useVoiceControls, type SpeechLine } from "../../voice/hooks/useVoiceControls.js";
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
import { useSentMessageRecall } from "../hooks/useSentMessageRecall.js";
import { leaveMessageEdit } from "../returned-words.js";

/** What the message line is handed: the composer's props and, for a measuring caller, its box. */
export interface DraftLineProps extends ComposerProps {
  /** The box the draft scrolls in, for the composer that measures what surrounds it. */
  readonly scrollerRef?: React.RefObject<HTMLDivElement | null>;
  /** Send, drawn at the line's right end. */
  readonly send: React.ReactNode;
  readonly voice?:
    | Pick<Parameters<typeof useVoiceControls>[0], "sessionId" | "region" | "send" | "caret">
    | undefined;
}

/** The message line over the session's draft, with Send at its right end. */
export function DraftLine(props: DraftLineProps): React.JSX.Element {
  const shape = useSessionStore(props.sessionStore, selectSessionShape);
  const { composerRequests } = props.sessionStore;
  const edit = useSyncExternalStore(composerRequests.subscribe, composerRequests.editSnapshot);
  const draftKey = composerDraftKey(props.sessionStore.sessionId);
  return (
    <>
      {props.voice ? (
        <SpokenLine {...props} voice={props.voice} draftKey={draftKey} shape={shape} />
      ) : (
        <MessageLine {...props} draftKey={draftKey} shape={shape} />
      )}
      {edit?.discardRequested === true ? (
        <div className="meridian-composer__discard">
          Discard changes?
          <button
            type="button"
            className="meridian-disclosure-trigger"
            onClick={() => composerRequests.publishEdit({ ...edit, discardRequested: false })}
          >
            Keep editing
          </button>
          <button
            type="button"
            className="meridian-disclosure-trigger"
            onClick={() => composerRequests.publishEdit(undefined, true)}
          >
            Discard
          </button>
        </div>
      ) : null}
    </>
  );
}

/** The same input follows the picked draft and the session's line, with focus at entry. */
export function MessageLine(
  props: Pick<DraftLineProps, "draftStore" | "scrollerRef" | "send"> & {
    readonly speech?: SpeechLine | undefined;
    readonly bridge?: ComposerProps["bridge"];
    readonly sessionStore?: ComposerProps["sessionStore"];
    readonly draftKey: string;
    readonly shape: SessionShape | undefined;
  },
): React.JSX.Element {
  const { draftStore, draftKey, shape, speech } = props;
  const preview = speech?.preview;
  const placeholder =
    speech?.placeholder ?? (shape === undefined ? undefined : DRAFT_PLACEHOLDERS[shape]);
  const { text } = useComposerDraftText(draftStore, draftKey);
  const lineRef = useRef<HTMLTextAreaElement | null>(null);
  const recall = useSentMessageRecall(props, lineRef);
  const onChange = useCallback(
    (event: React.ChangeEvent<HTMLTextAreaElement>) => {
      recall.cancel();
      draftStore.write(draftKey, event.currentTarget.value);
    },
    [draftStore, draftKey, recall],
  );
  const { sessionStore } = props;
  const onKeyDown = useCallback(
    (event: React.KeyboardEvent<HTMLTextAreaElement>) => {
      // A message on its way: its text and the reply's are parsed soon, so the parser starts now.
      wakeMarkdownWorker();
      recall.onDraftKey(event);
      // Escape handles an edit before anything below it on the ladder.
      if (event.key === "Escape" && sessionStore !== undefined && leaveMessageEdit(sessionStore)) {
        event.preventDefault();
        event.stopPropagation();
      }
    },
    [sessionStore, recall],
  );

  // Lets a view elsewhere in the window ask for the caret. The ask carries nothing, and one
  // arriving while no composer is mounted reaches nobody.
  const { isCommandTarget, isFocused } = useSessionViews();
  useEffect(
    () =>
      isCommandTarget
        ? subscribeToComposerFocus(() => {
            lineRef.current?.focus();
          })
        : undefined,
    [isCommandTarget],
  );
  // Entering the session puts the caret here, once: a session come back to has claimed it already.
  // Claimed at mount only, so a store handed to a line already drawn never pulls the caret
  // mid-session, and taken only while no field outside the composer takes typing, so a line
  // mounted again after its first mount failed leaves the caret with the shell that has it.
  const wasFocused = useRef(isFocused);
  const entryCaretAtMount = useRef(props.sessionStore?.entryCaret);
  const rowRef = useRef<HTMLDivElement | null>(null);
  useEffect(() => {
    const row = rowRef.current;
    if (
      wasFocused.current &&
      entryCaretAtMount.current?.claim() !== false &&
      row !== null &&
      isCaretFreeFor(row)
    ) {
      lineRef.current?.focus();
    }
  }, []);

  return (
    <div ref={rowRef} className="meridian-composer__send">
      {recall.search ? (
        <>
          <input
            ref={recall.searchInput}
            type="text"
            className="meridian-form__input"
            aria-label="Search sent messages"
            placeholder="Search sent messages"
            value={recall.search.query}
            onChange={(event) => recall.find(event.currentTarget.value)}
            onKeyDown={recall.onSearchKey}
            onBlur={recall.cancel}
          />
          <div className="meridian-composer__sent-match" role="status">
            {recall.search.match?.text ?? (recall.search.exhausted ? "No match." : null)}
          </div>
        </>
      ) : null}
      {recall.failure ? <div role="alert">{recall.failure}</div> : null}
      <div className="meridian-composer__line-row">
        <TextBox
          fieldRef={lineRef}
          {...(props.scrollerRef === undefined ? {} : { scrollerRef: props.scrollerRef })}
          className={DRAFT_LINE_CLASS_NAME}
          aria-label="Message"
          placeholder={placeholder}
          value={preview?.text ?? text}
          readOnly={speech?.locked}
          overlay={
            preview?.text ? (
              <>
                {preview.before}
                <span className="meridian-composer__hearing">{preview.interim}</span>
                {preview.after}
              </>
            ) : undefined
          }
          rows={1}
          // Grow to the cap, then scroll inside the box so the transcript keeps its room.
          maxRows={COMPOSER_DRAFT_MAX_ROWS}
          onChange={onChange}
          onKeyDown={onKeyDown}
        />
        {props.send}
        {speech?.heard ? <span className="meridian-composer__hearing">{speech.heard}</span> : null}
      </div>
    </div>
  );
}

function SpokenLine(
  props: DraftLineProps & {
    readonly voice: NonNullable<DraftLineProps["voice"]>;
    readonly draftKey: string;
    readonly shape: SessionShape | undefined;
  },
): React.JSX.Element {
  const speech = useVoiceControls({ ...props, ...props.voice });
  return <MessageLine {...props} speech={speech} />;
}
