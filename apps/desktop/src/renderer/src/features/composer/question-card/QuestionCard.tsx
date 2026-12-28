import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useEffect, useRef, useState } from "react";
import { isHTMLElement } from "@floating-ui/utils/dom";
import { useViewDismissal } from "#renderer/hooks/useViewDismissal.js";
import { isPlainEscape, isVisibleKeyTarget } from "#renderer/lib/editable-target.js";

import type {
  QuestionAskedPayload,
  QuestionClose,
  QuestionPrompt,
  QuestionResolveRequest,
} from "@ai-sidekicks/contracts/question";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import {
  useQuestionDrafts,
  type QuestionDraft,
  type QuestionDraftsHandle,
} from "./hooks/useQuestionDrafts.js";
import { BrowserQuestion } from "./BrowserQuestion.js";
import { NumberAnswerField } from "./NumberAnswerField.js";
import { SecretAnswerField } from "./SecretAnswerField.js";
import { TypedAnswerField } from "./TypedAnswerField.js";
import { QuestionHeader } from "./QuestionHeader.js";
import type {
  AnswerDelivery,
  QuestionReading,
} from "#renderer/store/session/events/question-reading.js";

import "./QuestionCard.css";

/** A tool form supplies close actions. Agent questions are paged and delivered together. */
export interface QuestionCardProps {
  readonly unavailable?: string | undefined;
  readonly question: QuestionReading;
  readonly questions: QuestionAskedPayload["questions"];
  readonly delivery: AnswerDelivery;
  readonly onAnswer: (answers: NonNullable<QuestionResolveRequest["answers"]>) => void;
  readonly onClose?: ((choice: QuestionClose) => void) | undefined;
  readonly onDismiss?: (() => void) | undefined;
  readonly isWaitingForRun?: boolean;
}

/** Key all local state, including masked fields, to the daemon's question record. */
export function QuestionCard(props: QuestionCardProps): React.JSX.Element {
  const prompt = props.questions[0];
  if (prompt.kind === "url" && props.onClose !== undefined) {
    return (
      <BrowserQuestion
        unavailable={props.unavailable}
        key={props.question.questionId}
        prompt={prompt}
        delivery={props.delivery}
        waiting={props.isWaitingForRun === true}
        onDone={() => props.onAnswer([{ kind: "typed", text: "Done" }])}
        onClose={props.onClose}
      />
    );
  }
  return <QuestionPages key={props.question.questionId} {...props} />;
}

/** Options share one presentation in the transcript and on a held question card. */
export function AnswerRows({
  rows,
  several,
  disabled,
}: {
  readonly rows: readonly AnswerRow[];
  readonly several: boolean;
  readonly disabled?: boolean;
}): React.JSX.Element | null {
  const [focused, setFocused] = useState(0);
  if (rows.length === 0) return null;
  return (
    <div className="meridian-input-ask__choices">
      <ul className="meridian-input-ask__options" aria-label="the answers this question offers">
        {rows.map((row, index) => {
          const label = row.label.replace(/\s*\(Recommended\)$/u, "");
          return (
            <li key={row.label}>
              <button
                type="button"
                className="meridian-input-ask__option meridian-action-button"
                disabled={disabled}
                aria-pressed={row.isPressed}
                onFocus={() => setFocused(index)}
                onClick={row.press}
              >
                <span
                  aria-hidden="true"
                  className={several ? "meridian-input-ask__box" : "meridian-input-ask__radio"}
                >
                  {several && row.isPressed ? <Glyph name="check" /> : null}
                </span>
                <span className="meridian-composer-answer">
                  <span>
                    {label}
                    {label !== row.label ? (
                      <span className="meridian-composer-answer__recommended"> · Recommended</span>
                    ) : null}
                  </span>
                  {row.description === undefined ? null : (
                    <span className="meridian-input-ask__option-description">
                      {row.description}
                    </span>
                  )}
                </span>
                {index < 9 ? <kbd aria-hidden="true">{index + 1}</kbd> : null}
              </button>
            </li>
          );
        })}
      </ul>
      {rows.some((row) => row.preview !== undefined) ? (
        <pre className="meridian-input-ask__preview">{rows[focused]?.preview}</pre>
      ) : null}
    </div>
  );
}

function QuestionPages(props: QuestionCardProps): React.JSX.Element | null {
  const { questions, delivery, onClose } = props;
  const isTool = onClose !== undefined;
  const [page, setPage] = useState(0);
  const [attempts, setAttempts] = useState(0);
  const form = useRef<HTMLFormElement>(null);
  const drafts = useQuestionDrafts(questions, delivery.status);
  const requested = props.onDismiss !== undefined;
  const locked = useConversationLock() !== undefined;
  const disabled =
    props.unavailable !== undefined ||
    props.isWaitingForRun === true ||
    (locked && requested && !isTool);
  const opener = useRef<HTMLElement | undefined>(undefined);
  const dismissQuestion = useViewDismissal("question", () => {
    const root = form.current;
    const dismiss = props.onDismiss;
    if (!root || !dismiss || isTool || props.isWaitingForRun || !isVisibleKeyTarget(root))
      return undefined;
    return () => {
      if (root.contains(root.ownerDocument.activeElement))
        opener.current?.focus({ preventScroll: true });
      dismiss();
    };
  });
  useEffect(() => {
    const root = form.current;
    if (root === null || disabled) return;
    const active = root.ownerDocument.activeElement;
    if (requested && isHTMLElement(active) && !root.contains(active)) opener.current ??= active;
    if (
      requested ||
      active === root.ownerDocument.body ||
      (active !== null && root.contains(active))
    ) {
      root
        .querySelector<HTMLElement>("section button,section input,section textarea")
        ?.focus({ preventScroll: true });
    }
  }, [page, requested, disabled]);
  if ((!props.unavailable && delivery.status === "delivering") || delivery.status === "accepted")
    return null;
  const current = questions[page] ?? questions[0];
  const isLast = page === questions.length - 1;
  const canSkip = !isTool && current.required !== true;
  const canContinue = isTool || !drafts.results[page]?.missing;
  const advance = (skip: boolean): void => {
    if (disabled) return;
    const invalid = isTool
      ? drafts.results.findIndex((result) => result.issue !== undefined)
      : drafts.results[page]?.issue === undefined
        ? -1
        : 0;
    if (!skip && invalid >= 0) {
      form.current
        ?.querySelectorAll("section")
        .item(invalid)
        ?.querySelector<HTMLElement>("input,button,textarea")
        ?.focus();
      setAttempts((count) => count + 1);
      return;
    }
    if (!isTool && !isLast) {
      if (skip) drafts.skip(page);
      setAttempts(0);
      setPage(page + 1);
      return;
    }
    const answers = drafts.complete(skip ? page : undefined);
    if (answers !== undefined) props.onAnswer(answers);
  };
  const keyDown = (event: React.KeyboardEvent<HTMLFormElement>): void => {
    if (disabled || event.nativeEvent.isComposing || event.altKey || event.ctrlKey || event.metaKey)
      return;
    dismissQuestion?.(event);
    if (event.defaultPrevented) return;
    if (isPlainEscape(event.nativeEvent) && onClose !== undefined) {
      event.preventDefault();
      event.stopPropagation();
      if (!event.repeat) onClose("canceled");
      return;
    }
    const target = event.target as HTMLElement;
    if (
      event.key === "Enter" &&
      !event.shiftKey &&
      !target.closest(".meridian-input-ask__actions")
    ) {
      event.preventDefault();
      advance(false);
      return;
    }
    if (target.matches("input,textarea")) return;
    const scope = target.closest("section") ?? event.currentTarget;
    const options = scope.querySelectorAll<HTMLButtonElement>(".meridian-input-ask__option");
    if (options.length === 0) return;
    if (/^[1-9]$/u.test(event.key)) {
      const option = options[Number(event.key) - 1];
      if (option !== undefined) {
        event.preventDefault();
        option.focus();
        option.click();
      }
    } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const index = Array.from(options).findIndex((option) => option === target);
      const offset = event.key === "ArrowDown" ? 1 : -1;
      options[
        index < 0
          ? offset === 1
            ? 0
            : options.length - 1
          : (index + offset + options.length) % options.length
      ]?.focus();
    }
  };
  return (
    <form
      ref={form}
      className="meridian-composer-prompt meridian-input-ask"
      noValidate
      onKeyDown={keyDown}
      onSubmit={(event) => {
        event.preventDefault();
        advance(false);
      }}
    >
      <QuestionHeader header={current.header} title={current.text}>
        {isTool || questions.length === 1 ? null : (
          <span className="meridian-composer-prompt__page">
            {page + 1} of {questions.length}
          </span>
        )}
      </QuestionHeader>
      {props.isWaitingForRun === true ? (
        <p className="meridian-input-ask__heading">Waiting for the run</p>
      ) : null}
      <fieldset
        className="meridian-input-ask__fields"
        disabled={disabled && props.unavailable === undefined}
      >
        {questions.map((prompt, index) => {
          const draft = drafts.drafts[index];
          const result = drafts.results[index];
          if (draft === undefined || (!isTool && index !== page)) return null;
          return (
            <section key={index} className="meridian-input-ask__question">
              {isTool && index > 0 ? (
                <h3 className="meridian-composer-prompt__title">{prompt.text}</h3>
              ) : null}
              {prompt.description === undefined ? null : (
                <p className="meridian-input-ask__heading">{prompt.description}</p>
              )}
              {prompt.heading === undefined || (isTool && index > 0) ? null : (
                <p className="meridian-input-ask__heading">{prompt.heading}</p>
              )}
              {!props.unavailable && (
                <AnswerFields
                  prompt={prompt}
                  draft={draft}
                  questionIndex={index}
                  questionDrafts={drafts}
                  attempts={attempts}
                />
              )}
              {!props.unavailable &&
              attempts > 0 &&
              prompt.kind !== "integer" &&
              prompt.kind !== "number" &&
              result?.issue !== undefined ? (
                <AnnouncedLine
                  element="p"
                  className="meridian-input-ask__issue"
                  words={result.issue}
                  politeness="assertive"
                  attempt={attempts}
                />
              ) : null}
            </section>
          );
        })}
        {props.unavailable ? (
          <p>{props.unavailable}</p>
        ) : (
          <div className="meridian-input-ask__actions">
            {canSkip ? (
              <button
                type="button"
                className="meridian-clickable-word"
                onClick={() => advance(true)}
              >
                Skip
              </button>
            ) : null}
            {page === 0 ? null : (
              <button
                type="button"
                className="meridian-clickable-word"
                onClick={() => {
                  setAttempts(0);
                  setPage(page - 1);
                }}
              >
                Back
              </button>
            )}
            {onClose === undefined ? null : (
              <>
                <button
                  type="button"
                  className="meridian-clickable-word"
                  onClick={() => onClose("canceled")}
                >
                  Cancel
                </button>
                <button
                  type="button"
                  className="meridian-clickable-word"
                  onClick={() => onClose("declined")}
                >
                  Decline
                </button>
              </>
            )}
            <button
              type="submit"
              className="meridian-action-button meridian-action-button--compact meridian-accent-fill"
              disabled={!canContinue}
            >
              {isTool ? "Accept" : isLast ? "Answer" : "Next"}
            </button>
          </div>
        )}
      </fieldset>
      {!props.unavailable && delivery.status === "refused" ? (
        <InlineRefusal {...delivery.refusal} />
      ) : null}
    </form>
  );
}

function AnswerFields(props: {
  readonly prompt: QuestionPrompt;
  readonly draft: QuestionDraft;
  readonly questionIndex: number;
  readonly questionDrafts: QuestionDraftsHandle;
  readonly attempts: number;
}): React.JSX.Element {
  const { prompt, draft, questionIndex, questionDrafts } = props;
  const typeAnswer = (text: string, unreadableNumber?: boolean): void =>
    questionDrafts.typeAnswer(questionIndex, text, unreadableNumber);
  if (prompt.secret)
    return (
      <SecretAnswerField
        questionText={prompt.text}
        value={draft.secretValue}
        onValueChange={(value) => questionDrafts.enterSecret(questionIndex, value)}
      />
    );
  switch (prompt.kind) {
    case "url":
      throw new Error("A browser question must be a tool server request");
    case "number":
    case "integer":
      return (
        <NumberAnswerField
          prompt={prompt}
          draft={draft}
          issue={questionDrafts.results[questionIndex]?.issue}
          onDraftChange={typeAnswer}
          attempts={props.attempts}
        />
      );
    case "flag":
      return (
        <AnswerRows
          several={false}
          rows={FLAG_ROWS.map(({ label, typedText }) => ({
            label,
            isPressed: draft.typedText === typedText,
            press: () => typeAnswer(typedText),
          }))}
        />
      );
    case "choice":
    case "text": {
      const hasOptions = prompt.options.length > 0;
      return (
        <>
          <AnswerRows
            several={prompt.severalAnswers}
            rows={prompt.options.map((option) => ({
              ...option,
              isPressed: draft.picks.includes(option.label),
              press: () => questionDrafts.pickOption(questionIndex, option.label),
            }))}
          />
          {hasOptions && prompt.required !== undefined ? null : (
            <TypedAnswerField
              isAlternative={hasOptions}
              label={hasOptions ? "Something else…" : prompt.text}
              placeholder={prompt.placeholder ?? (hasOptions ? "Something else…" : undefined)}
              draft={draft.typedText}
              onDraftChange={typeAnswer}
            />
          )}
        </>
      );
    }
  }
}

interface AnswerRow {
  readonly label: string;
  readonly description?: string;
  readonly preview?: string;
  readonly isPressed: boolean;
  readonly press: () => void;
}

const FLAG_ROWS = [
  { label: "Yes", typedText: "true" },
  { label: "No", typedText: "false" },
] as const;
