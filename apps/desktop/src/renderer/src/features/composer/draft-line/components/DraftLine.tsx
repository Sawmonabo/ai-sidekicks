// The composer's message line: the draft field with Send at its right end. The text is the draft
// store's: this line reads the session's draft key and writes every edit back, so a remount or a
// return to the session finds the text where it was left.

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { visibleSessionsTrackList } from "#renderer/store/window/store.js";
import { ViewDismissalsContext } from "#renderer/hooks/useViewDismissal.js";
import { isPlainEscape, isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import { useCallback, useContext, useLayoutEffect, useRef, useSyncExternalStore } from "react";
import { wakeMarkdownWorker } from "#renderer/components/Markdown/worker/wake.js";
import { useVoiceControls, type SpeechLine } from "../../voice/hooks/useVoiceControls.js";
import { TextBox } from "#renderer/components/TextBox/TextBox.js";
import { subscribeToComposerFocus } from "../../focus-requests.js";
import { useHasPendingApprovals } from "../../approval/components/PendingApprovals.js";
import { useQuestionAccess } from "../../question-card/QueuedQuestions.js";
import { useHasWaitingQuestion } from "../../question-card/SessionQuestions.js";
import { readComposerTarget } from "../../target.js";
import { type SessionShape } from "@ai-sidekicks/contracts/session/methods";
import { type ComposerProps } from "#renderer/registries/composer/registry.js";
import { COMPOSER_DRAFT_MAX_ROWS } from "../../bounds.js";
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
  // A conversation lock replaces the voice-enabled field while the composer is inert.
  const resumeTyping = useRef(false);
  const line = { ...props, draftKey, shape, resumeTyping };
  return (
    <>
      {props.voice ? <SpokenLine {...line} voice={props.voice} /> : <MessageLine {...line} />}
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
    readonly frameStore?: ComposerProps["frameStore"];
    readonly sessionStore?: ComposerProps["sessionStore"];
    readonly resumeTyping?: React.RefObject<boolean>;
    readonly draftKey: string;
    readonly shape: SessionShape | undefined;
  },
): React.JSX.Element {
  const { draftStore, draftKey, shape, speech } = props;
  const preview = speech?.preview;
  const placeholder =
    speech?.placeholder ?? (shape === undefined ? undefined : DRAFT_PLACEHOLDERS[shape]);
  const {
    fieldRef: lineRef,
    onChange: writeInput,
    value: text,
  } = useDraftInput(draftStore, draftKey);
  // Never send or autosave provisional words. Typing and dictation have
  // priority and the ordinary draft hand-back merges only a confirmed cut.
  const returning = !text && !speech?.locked && !preview ? props.returning : undefined;
  const recall = useSentMessageRecall(props, lineRef);
  const onChange = useCallback(
    (event: React.ChangeEvent<HTMLTextAreaElement>) => {
      recall.cancel();
      writeInput(event);
    },
    [writeInput, recall],
  );
  const { sessionStore, frameStore } = props;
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

  const { isCommandTarget, isFocused, isFrameFolded } = useSessionViews();
  const view = useContext(ViewDismissalsContext);
  const waiting = useHasWaitingQuestion();
  const approval = useHasPendingApprovals();
  const questions = useQuestionAccess();
  useLayoutEffect(() => {
    if (!isCommandTarget) return;
    return subscribeToComposerFocus((typing) => {
      const line = lineRef.current;
      if (!line) return;
      if (!typing) {
        line.focus();
        return;
      }
      if (
        typing.event.currentTarget !== line.ownerDocument.defaultView ||
        !sessionStore ||
        sessionStore.sessionId !== typing.sessionId ||
        !frameStore ||
        frameStore.activeSessionId !== typing.sessionId ||
        visibleSessionsTrackList(frameStore.getState()) !== undefined ||
        !isVisibleKeyTarget(line) ||
        line.disabled ||
        line.readOnly ||
        line.value !== (draftStore.read(draftKey)?.text ?? "") ||
        sessionStore.composerRequests.editSnapshot() ||
        waiting ||
        approval ||
        questions?.current() === false ||
        view?.dismissals.first(typing.event)
      )
        return;
      const state = sessionStore.snapshot();
      if (
        !state.initialized ||
        state.isReplaying ||
        state.degradedCause ||
        readComposerTarget(sessionStore).kind === "run"
      )
        return;
      // Focus before the browser's text insertion so the ordinary input and undo path runs once.
      line.focus({ preventScroll: true });
      line.setSelectionRange(line.value.length, line.value.length);
    });
  }, [
    isCommandTarget,
    sessionStore,
    frameStore,
    draftStore,
    draftKey,
    waiting,
    approval,
    questions,
    view,
    lineRef,
  ]);
  // Claim entry once. Revealing a mounted conversation restores typing only if the
  // previous control disappeared, so another editor or a terminal keeps its focus.
  const wasFocused = useRef<boolean | undefined>(undefined);
  const entryCaretAtMount = useRef(props.sessionStore?.entryCaret);
  const rowRef = useRef<HTMLDivElement | null>(null);
  const { resumeTyping } = props;
  useLayoutEffect(() => {
    const line = lineRef.current;
    if (!line || !resumeTyping) return;
    return () => {
      if (line === line.ownerDocument.activeElement) resumeTyping.current = true;
    };
  }, [lineRef, resumeTyping]);
  useLayoutEffect(() => {
    const previous = wasFocused.current;
    wasFocused.current = isFocused;
    const row = rowRef.current;
    if (
      !isFocused ||
      row === null ||
      row.closest("[inert]") ||
      (previous === true && !isFrameFolded)
    )
      return;
    const { activeElement, body } = row.ownerDocument;
    const takeFocus =
      previous === undefined && !resumeTyping?.current
        ? entryCaretAtMount.current?.claim() !== false && isCaretFreeFor(row)
        : activeElement === body || activeElement?.closest("[inert]") != null;
    if (resumeTyping) resumeTyping.current = false;
    if (takeFocus) lineRef.current?.focus();
  }, [isFocused, isFrameFolded, lineRef, resumeTyping]);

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
    readonly resumeTyping: React.RefObject<boolean>;
    readonly draftKey: string;
    readonly shape: SessionShape | undefined;
  },
): React.JSX.Element {
  const speech = useVoiceControls({ ...props, ...props.voice });
  return <MessageLine {...props} speech={speech} />;
}
