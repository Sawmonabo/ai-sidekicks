import { useEffect, useState } from "react";

import type {
  QuestionAnswer,
  QuestionPrompt,
  QuestionResolveRequest,
} from "@ai-sidekicks/contracts/question";
import type { AnswerDelivery } from "#renderer/store/session/events/question-reading.js";

/** A masked answer stays in component state until the record closes. */
export interface QuestionDraft {
  readonly picks: readonly string[];
  readonly typedText: string;
  readonly secretValue: string;
  readonly unreadableNumber: boolean;
  readonly isSkipped: boolean;
}

/** The record's drafts in page order. Skipping never leaks the draft to the wire. */
export interface QuestionDraftsHandle {
  readonly drafts: readonly QuestionDraft[];
  readonly results: readonly DraftResult[];
  readonly complete: (skip?: number) => NonNullable<QuestionResolveRequest["answers"]> | undefined;
  readonly pickOption: (index: number, label: string) => void;
  readonly typeAnswer: (index: number, text: string, unreadableNumber?: boolean) => void;
  readonly enterSecret: (index: number, value: string) => void;
  readonly skip: (index: number) => void;
}

const EMPTY_DRAFT: QuestionDraft = {
  picks: [],
  typedText: "",
  secretValue: "",
  unreadableNumber: false,
  isSkipped: false,
};

/** Holds one draft per page in a component keyed by question id. */
export function useQuestionDrafts(
  questions: readonly QuestionPrompt[],
  deliveryStatus: AnswerDelivery["status"],
): QuestionDraftsHandle {
  const [drafts, setDrafts] = useState<readonly QuestionDraft[]>(() => questions.map(initialDraft));
  useEffect(() => {
    if (deliveryStatus === "accepted") setDrafts([]);
  }, [deliveryStatus]);
  const update = (index: number, change: Partial<QuestionDraft>): void => {
    setDrafts((current) =>
      current.map((draft, i) => (i === index ? { ...draft, isSkipped: false, ...change } : draft)),
    );
  };
  const results = questions.map((prompt, index) => answerOf(drafts[index] ?? EMPTY_DRAFT, prompt));
  return {
    drafts,
    results,
    complete: (skip) => {
      const [first, ...rest] = results.map(({ answer }, index): QuestionAnswer | undefined =>
        index === skip ? { kind: "skipped" } : answer,
      );
      if (first === undefined || !rest.every((answer) => answer !== undefined)) return undefined;
      return [first, ...rest];
    },
    pickOption: (index, label) => {
      const picked = drafts[index]?.picks ?? [];
      const several = questions[index]?.severalAnswers === true;
      const picks = several
        ? picked.includes(label)
          ? picked.filter((item) => item !== label)
          : [...picked, label]
        : [label];
      update(index, several ? { picks } : { picks, typedText: "" });
    },
    typeAnswer: (index, typedText, unreadableNumber = false) =>
      update(index, {
        typedText,
        unreadableNumber,
        ...(allowsAdditionalText(questions[index]) ? {} : { picks: [] }),
      }),
    enterSecret: (index, secretValue) => update(index, { secretValue }),
    skip: (index) => update(index, { ...EMPTY_DRAFT, isSkipped: true }),
  };
}

function initialDraft(prompt: QuestionPrompt): QuestionDraft {
  const value = prompt.default;
  if (prompt.secret || value === undefined) return EMPTY_DRAFT;
  if (Array.isArray(value) || (typeof value === "string" && prompt.options.length > 0)) {
    if (prompt.options.length === 0 || (prompt.kind !== "text" && prompt.kind !== "choice"))
      return EMPTY_DRAFT;
    const labels = typeof value === "string" ? [value] : value;
    const options = new Set(prompt.options.map((option) => option.label));
    return labels.every((label) => options.has(label))
      ? { ...EMPTY_DRAFT, picks: labels }
      : EMPTY_DRAFT;
  }
  return { ...EMPTY_DRAFT, typedText: String(value) };
}

function allowsAdditionalText(prompt: QuestionPrompt | undefined): boolean {
  return (
    prompt !== undefined &&
    prompt.options.length > 0 &&
    prompt.severalAnswers &&
    prompt.required === undefined
  );
}

type DraftResult =
  | { readonly answer: QuestionAnswer; readonly issue?: never; readonly missing?: never }
  | { readonly issue: string; readonly missing?: true; readonly answer?: never };

function answerOf(draft: QuestionDraft, prompt: QuestionPrompt): DraftResult {
  if (draft.isSkipped) return { answer: { kind: "skipped" } };
  const empty: DraftResult =
    prompt.required === false
      ? { answer: { kind: "skipped" } }
      : { issue: "Fill in this field", missing: true };
  if (prompt.secret)
    return draft.secretValue.trim().length > 0
      ? { answer: { kind: "secret", value: draft.secretValue } }
      : empty;
  const [first, ...others] = draft.picks;
  const text = draft.typedText.trim().length > 0 ? draft.typedText : undefined;
  if (first !== undefined)
    return {
      answer: {
        kind: "picked",
        labels: [first, ...others],
        ...(text !== undefined && allowsAdditionalText(prompt) ? { text } : {}),
      },
    };
  // An unreadable number and a deliberately empty optional field both have an empty DOM value.
  if (draft.unreadableNumber) return { issue: "That is not a number." };
  if (text === undefined) return empty;
  if (prompt.kind === "number" || prompt.kind === "integer") {
    const number = Number(text);
    if (!Number.isFinite(number)) return { issue: "That is not a number." };
    if (prompt.kind === "integer" && !Number.isInteger(number))
      return { issue: "That is not a whole number" };
    if (prompt.minimum !== undefined && number < prompt.minimum)
      return { issue: `Enter ${String(prompt.minimum)} or more` };
    if (prompt.maximum !== undefined && number > prompt.maximum)
      return { issue: `Enter ${String(prompt.maximum)} or less` };
  }
  return { answer: { kind: "typed", text } };
}
