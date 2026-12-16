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
  readonly isSkipped: boolean;
}

/** The record's drafts in page order. Skipping never leaks the draft to the wire. */
export interface QuestionDraftsHandle {
  readonly drafts: readonly QuestionDraft[];
  readonly answers: readonly (QuestionAnswer | undefined)[];
  readonly complete: (skip?: number) => NonNullable<QuestionResolveRequest["answers"]> | undefined;
  readonly pickOption: (index: number, label: string) => void;
  readonly typeAnswer: (index: number, text: string) => void;
  readonly enterSecret: (index: number, value: string) => void;
  readonly skip: (index: number) => void;
}

const EMPTY_DRAFT: QuestionDraft = { picks: [], typedText: "", secretValue: "", isSkipped: false };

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
  const answers = questions.map((prompt, index) => answerOf(drafts[index] ?? EMPTY_DRAFT, prompt));
  return {
    drafts,
    answers,
    complete: (skip) => {
      const [first, ...rest] = answers.map((answer, index): QuestionAnswer | undefined =>
        index === skip ? { kind: "skipped" } : answer,
      );
      if (first === undefined || !rest.every((answer) => answer !== undefined)) return undefined;
      return [first, ...rest];
    },
    pickOption: (index, label) => {
      const picked = drafts[index]?.picks ?? [];
      const picks =
        questions[index]?.severalAnswers === true
          ? picked.includes(label)
            ? picked.filter((item) => item !== label)
            : [...picked, label]
          : [label];
      update(index, { picks, typedText: "" });
    },
    typeAnswer: (index, typedText) => update(index, { picks: [], typedText }),
    enterSecret: (index, secretValue) => update(index, { secretValue }),
    skip: (index) => update(index, { ...EMPTY_DRAFT, isSkipped: true }),
  };
}

function initialDraft(prompt: QuestionPrompt): QuestionDraft {
  const value = prompt.default;
  if (prompt.secret || value === undefined) return EMPTY_DRAFT;
  if (typeof value === "string" && prompt.options.length > 0)
    return { ...EMPTY_DRAFT, picks: [value] };
  if (Array.isArray(value)) return { ...EMPTY_DRAFT, picks: value };
  return { ...EMPTY_DRAFT, typedText: String(value) };
}

function answerOf(draft: QuestionDraft, prompt: QuestionPrompt): QuestionAnswer | undefined {
  if (draft.isSkipped) return { kind: "skipped" };
  if (prompt.secret)
    return draft.secretValue.trim().length > 0
      ? { kind: "secret", value: draft.secretValue }
      : undefined;
  const [first, ...others] = draft.picks;
  if (first !== undefined) return { kind: "picked", labels: [first, ...others] };
  if (draft.typedText.trim().length > 0) return { kind: "typed", text: draft.typedText };
  return prompt.required === false ? { kind: "skipped" } : undefined;
}
