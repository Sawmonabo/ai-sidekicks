// The composer's message line: the draft field with Send at its right end. The text is the draft
// store's: this line reads the session's draft key and writes every edit back, so a remount or a
// return to the session finds the text where it was left.

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { isPlainEscape } from "#renderer/lib/editable-target.js";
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
import { useDraftInput } from "../hooks/useDraftInput.js";
import { leaveMessageEdit } from "../returned-words.js";

/** What the message line is handed: the composer's props and, for a measuring caller, its box. */
export interface DraftLineProps extends ComposerProps {
  /** The box the draft scrolls in, for the composer that measures what surrounds it. */
  readonly scrollerRef?: React.RefObject<HTMLDivElement | null>;
  /** Send, drawn at the line's right end. */
  readonly send: React.ReactNode;
  /** Provisional words from the current turn while Stop confirms the queue item. */
  readonly returning?: string | undefined;
  readonly voice?:
    | Pick<Parameters<typeof useVoiceControls>[0], "sessionId" | "region" | "toggleVoice" | "caret">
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
  props: Pick<DraftLineProps, "draftStore" | "scrollerRef" | "send" | "returning"> & {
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
  // Never send or autosave provisional words. Typing and dictation have
  // priority and the ordinary draft hand-back merges only a confirmed cut.
  const returning = !text && !speech?.locked && !preview ? props.returning : undefined;
  const { fieldRef: lineRef, onChange: writeInput } = useDraftInput(draftStore, draftKey);
  const recall = useSentMessageRecall(props, lineRef);
  const onChange = useCallback(
    (event: React.ChangeEvent<HTMLTextAreaElement>) => {
      recall.cancel();
      writeInput(event);
    },
    [writeInput, recall],
  );
  const { sessionStore } = props;
  const onKeyDown = useCallback(
    (event: React.KeyboardEvent<HTMLTextAreaElement>) => {
      // A message on its way: its text and the reply's are parsed soon, so the parser starts now.
      wakeMarkdownWorker();
      recall.onDraftKey(event);
      // Escape handles an edit before anything below it on the ladder.
      if (
        !event.repeat &&
        isPlainEscape(event.nativeEvent) &&
        sessionStore !== undefined &&
        leaveMessageEdit(sessionStore)
      ) {
        event.preventDefault();
        event.stopPropagation();
      }
    },
    [sessionStore, recall],
  );

  // Lets a view elsewhere in the window ask for the caret. The ask carries nothing, and one
  // arriving while no composer is mounted reaches nobody.
  const { isCommandTarget, isFocused, isFrameFolded } = useSessionViews();
  useEffect(
    () =>
      isCommandTarget
        ? subscribeToComposerFocus(() => {
            lineRef.current?.focus();
          })
        : undefined,
    [isCommandTarget],
  );
  // Claim entry once. Revealing a mounted conversation restores typing only if the
  // previous control disappeared, so another editor or a terminal keeps its focus.
  const wasFocused = useRef<boolean | undefined>(undefined);
  const entryCaretAtMount = useRef(props.sessionStore?.entryCaret);
  const rowRef = useRef<HTMLDivElement | null>(null);
  useEffect(() => {
    const previous = wasFocused.current;
    wasFocused.current = isFocused;
    const row = rowRef.current;
    if (!isFocused || row === null || (previous === true && !isFrameFolded)) return;
    const { activeElement, body } = row.ownerDocument;
    const takeFocus =
      previous === undefined
        ? entryCaretAtMount.current?.claim() !== false && isCaretFreeFor(row)
        : activeElement === body || activeElement?.closest("[inert]") != null;
    if (takeFocus) lineRef.current?.focus();
  }, [isFocused, isFrameFolded]);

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
          <AnnouncedLine
            element="div"
            className="meridian-composer__sent-match"
            words={recall.search.match?.text ?? (recall.search.exhausted ? "No match." : "")}
            politeness="polite"
          />
        </>
      ) : null}
      {recall.failure ? (
        <AnnouncedLine element="div" words={recall.failure} politeness="assertive" />
      ) : null}
      <div className="meridian-composer__line-row">
        <TextBox
          fieldRef={lineRef}
          {...(props.scrollerRef === undefined ? {} : { scrollerRef: props.scrollerRef })}
          className={DRAFT_LINE_CLASS_NAME}
          aria-label="Message"
          placeholder={returning ? undefined : placeholder}
          aria-description={returning}
          value={preview?.text ?? text}
          readOnly={speech?.locked}
          overlay={
            preview?.text ? (
              <>
                {preview.before}
                <span className="meridian-composer__hearing">{preview.interim}</span>
                {preview.after}
              </>
            ) : (
              returning
            )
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
