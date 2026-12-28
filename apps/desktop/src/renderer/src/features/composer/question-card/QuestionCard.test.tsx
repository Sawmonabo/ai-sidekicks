// The question card: the answers it hands its mount, a secret only ever as a secret, a number
// question drawn as the number field by its kind alone, refusing what that field cannot read,
// drafts that never cross to another record, and answers kept on screen when a delivery is
// refused.

import { fireEvent, render, within } from "@testing-library/react";
import { useState } from "react";
import { describe, expect, it } from "vitest";

import type {
  QuestionAnswer,
  QuestionAskedPayload,
  QuestionPrompt,
} from "@ai-sidekicks/contracts/question";

import {
  UNSENT_ANSWER_DELIVERY,
  type AnswerDelivery,
  type QuestionReading,
} from "#renderer/store/session/events/question-reading.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { liveRegionText } from "#test/helpers/live-region.js";
import { QuestionCard } from "./QuestionCard.js";

const OPEN_QUESTION: QuestionReading = {
  questionId: "019b793b-7b60-7a21-9f14-6b0c2a7d0e11",
  runId: undefined,
};

const BRANCH_QUESTION: QuestionPrompt = {
  header: "Branch",
  text: "Which branch should this land on?",
  kind: "choice",
  heading: "Landing the fix",
  options: [{ label: "develop", description: "The integration branch" }, { label: "main" }],
  severalAnswers: false,
  secret: false,
};

const NOTES_QUESTION: QuestionPrompt = {
  text: "Anything the reviewer should know?",
  kind: "text",
  options: [],
  severalAnswers: false,
  secret: false,
};

const QUESTIONS: QuestionAskedPayload["questions"] = [BRANCH_QUESTION, NOTES_QUESTION];

const SLIDES_QUESTION: QuestionPrompt = {
  text: "How many slides?",
  kind: "number",
  options: [],
  severalAnswers: false,
  secret: false,
  unit: "slides",
};

const TOKEN_QUESTION: QuestionPrompt = {
  header: "Deploy",
  text: "Paste the deploy token",
  kind: "text",
  options: [],
  severalAnswers: false,
  secret: true,
};

const REFUSED_DELIVERY: AnswerDelivery = {
  status: "refused",
  refusal: {
    code: "call-rejected",
    detail: "The background service is not answering.",
    origin: "daemon",
  },
};

function renderCard(onAnswer: (answers: QuestionAnswer[]) => void): HTMLElement {
  const { container } = render(
    <QuestionCard
      question={OPEN_QUESTION}
      questions={QUESTIONS}
      delivery={UNSENT_ANSWER_DELIVERY}
      onAnswer={onAnswer}
    />,
  );
  return container;
}

function questionSection(container: HTMLElement, index: number): HTMLElement {
  const section = container.querySelector<HTMLElement>(".meridian-input-ask__question");
  if (section === null) {
    throw new Error(`the question card drew no question ${String(index)}`);
  }
  return section;
}

function fieldOf(container: HTMLElement, index: number): HTMLTextAreaElement {
  return within(questionSection(container, index)).getByRole("textbox");
}

function page(container: HTMLElement, name: "Back" | "Next"): void {
  fireEvent.click(within(container).getByRole("button", { name }));
}

function answerButton(container: HTMLElement): HTMLButtonElement {
  return within(container).getByRole("button", { name: "Answer" });
}

/** The option row whose label is `label`; its accessible name also carries the description. */
function optionRow(container: HTMLElement, index: number, label: string): HTMLButtonElement {
  return within(questionSection(container, index)).getByRole("button", {
    name: new RegExp(`^${label}`),
  });
}

/** Makes `field` report text it cannot read as a number, as the platform's number field does. */
function readsAsBadInput(field: HTMLInputElement, badInput: boolean): void {
  Object.defineProperty(field, "validity", { configurable: true, value: { badInput } });
}

function pick(container: HTMLElement, index: number, label: string): void {
  fireEvent.click(optionRow(container, index, label));
}

function type(container: HTMLElement, index: number, text: string): void {
  fireEvent.change(fieldOf(container, index), { target: { value: text } });
}

/**
 * The card inside a holder that owns the delivery, as a mount does. The card is controlled,
 * so a case about what a press leaves on screen has to close that loop.
 */
function MountedWithDelivery(props: { readonly settled: AnswerDelivery }): React.JSX.Element {
  const [delivery, setDelivery] = useState<AnswerDelivery>(UNSENT_ANSWER_DELIVERY);
  return (
    <QuestionCard
      question={OPEN_QUESTION}
      questions={QUESTIONS}
      delivery={delivery}
      onAnswer={() => {
        setDelivery(props.settled);
      }}
    />
  );
}

describe("the answers it sends", () => {
  it("sends one answer per question, in record order, once every question has one", () => {
    const sent: QuestionAnswer[][] = [];
    const container = renderCard((answers) => sent.push(answers));

    pick(container, 0, "develop");
    page(container, "Next");
    expect(answerButton(container).disabled).toBe(true);
    fireEvent.click(answerButton(container));
    expect(sent).toStrictEqual([]);

    type(container, 1, "the flaky test is known");
    fireEvent.click(answerButton(container));

    expect(sent).toStrictEqual([
      [
        { kind: "picked", labels: ["develop"] },
        { kind: "typed", text: "the flaky test is known" },
      ],
    ]);
  });

  it("takes whichever of a marked row and typed text the person touched last", () => {
    const sent: QuestionAnswer[][] = [];
    const container = renderCard((answers) => sent.push(answers));
    pick(container, 0, "develop");
    page(container, "Next");
    type(container, 1, "none");
    page(container, "Back");
    type(container, 0, "a release branch");
    page(container, "Next");
    fireEvent.click(answerButton(container));
    page(container, "Back");
    pick(container, 0, "main");
    page(container, "Next");
    fireEvent.click(answerButton(container));

    expect(sent.map((answers) => answers[0])).toStrictEqual([
      { kind: "typed", text: "a release branch" },
      { kind: "picked", labels: ["main"] },
    ]);
  });
});

describe("a secret question", () => {
  it("draws one masked field and sends its value only as a secret", () => {
    // A `typed` answer is stored and a `secret` one is not, so a secret sent as `typed` would
    // be written down.
    const sent: QuestionAnswer[][] = [];
    const { container } = render(
      <QuestionCard
        question={OPEN_QUESTION}
        questions={[TOKEN_QUESTION]}
        delivery={UNSENT_ANSWER_DELIVERY}
        onAnswer={(answers) => sent.push(answers)}
      />,
    );
    const field = within(container).getByLabelText<HTMLInputElement>("Paste the deploy token");

    expect(field.type).toBe("password");
    expect(container.querySelector(".meridian-input-ask__options")).toBeNull();
    expect(container.textContent).not.toContain("Something else…");

    fireEvent.change(field, { target: { value: "tok-8f2c" } });
    fireEvent.click(answerButton(container));

    expect(sent).toStrictEqual([[{ kind: "secret", value: "tok-8f2c" }]]);
  });
});

describe("a number question", () => {
  // Mutation: a number question with no bounds drawn as the typed field sends "about ten" for a
  // count, which the daemon refuses only after the press.
  it("draws the number field with no bounds, refuses what it cannot read and sends nothing", () => {
    const sent: QuestionAnswer[][] = [];
    const { container } = render(
      <QuestionCard
        question={OPEN_QUESTION}
        questions={[SLIDES_QUESTION]}
        delivery={UNSENT_ANSWER_DELIVERY}
        onAnswer={(answers) => sent.push(answers)}
      />,
      { wrapper: LiveAnnouncerProvider },
    );
    const section = questionSection(container, 0);
    const field = within(section).getByRole<HTMLInputElement>("spinbutton", {
      name: "How many slides?",
    });
    expect(section.querySelector(".meridian-input-ask__unit")?.textContent).toBe("slides");
    expect(section.textContent).not.toContain("Something else…");

    fireEvent.input(field, { target: { value: "3" } });
    // What the platform's number field reports for text it cannot read: no value, a bad input.
    readsAsBadInput(field, true);
    fireEvent.input(field, { target: { value: "" } });
    fireEvent.click(answerButton(container));
    expect(section.textContent).toContain("That is not a number");
    expect(sent).toStrictEqual([]);

    readsAsBadInput(field, false);
    fireEvent.input(field, { target: { value: "12" } });
    fireEvent.click(answerButton(container));
    expect(section.textContent).not.toContain("That is not a number");
    expect(sent).toStrictEqual([[{ kind: "typed", text: "12" }]]);
  });
});

describe("another record", () => {
  it("starts another record's card from empty drafts", () => {
    const card = (question: QuestionReading): React.JSX.Element => (
      <QuestionCard
        question={question}
        questions={QUESTIONS}
        delivery={UNSENT_ANSWER_DELIVERY}
        onAnswer={() => undefined}
      />
    );
    const { container, rerender } = render(card(OPEN_QUESTION));
    pick(container, 0, "develop");
    page(container, "Next");
    type(container, 1, "the flaky test is known");

    rerender(card({ ...OPEN_QUESTION, questionId: "019b793b-7b60-7a21-9f14-6b0c2a7d0e12" }));

    expect(optionRow(container, 0, "develop").getAttribute("aria-pressed")).toBe("false");
    pick(container, 0, "develop");
    page(container, "Next");
    expect(fieldOf(container, 1).value).toBe("");
  });
});

describe("what became of the answer", () => {
  it("keeps the person's answers on screen when the answer was refused", () => {
    // A delivery that never reached the daemon must leave the answers to retry from.
    const { container } = render(<MountedWithDelivery settled={REFUSED_DELIVERY} />, {
      wrapper: LiveAnnouncerProvider,
    });

    pick(container, 0, "develop");
    page(container, "Next");
    type(container, 1, "the flaky test is known");
    fireEvent.click(answerButton(container));

    expect(fieldOf(container, 1).value).toBe("the flaky test is known");
    page(container, "Back");
    expect(optionRow(container, 0, "develop").getAttribute("aria-pressed")).toBe("true");
    expect(container.querySelector(".meridian-refusal")?.textContent).toBe(
      "The background service is not answering.",
    );
    expect(liveRegionText(container, "assertive")).toBe("The background service is not answering.");
  });
});
