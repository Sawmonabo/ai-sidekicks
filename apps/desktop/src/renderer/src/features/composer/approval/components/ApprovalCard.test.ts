// What an answer sends: an answer the contract accepts, no second press while one is in flight,
// the three answers in their fixed order with the standing allow absent where none is offered, a
// rule made only by the press whose label names it, the project scope and the host block only
// where offered, the `why not` line riding a decline, a keyboard-walkable row, and the provider's
// reason line whole under the summary, absent where the ask carries none. The card and the palette
// rows withdraw together on a settled refusal. Payload assertions drive the real `onResolve`, so
// they check the wire request.

import { createElement } from "react";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import type { ApprovalResolveRequest } from "@ai-sidekicks/contracts/approval";
import { describe, expect, it } from "vitest";

import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { approvalCommandRows, type ApprovalCommandInput } from "../contributions/commands.js";
import { isAcceptedAnswer, pendingRecord } from "../record.test-support.js";
import { ApprovalCard } from "./ApprovalCard.js";
import { approvalAnswersFor } from "../answers.js";
import { renderCard } from "./ApprovalCard.test-support.js";

/** The faces of the action row, by their words, in the order they stand. */
function answerFaces(): readonly string[] {
  const actions = screen.getByRole("toolbar", { name: "Answer this request" });
  return [...actions.querySelectorAll(".meridian-approval-card__action")].map(
    (face) => face.textContent,
  );
}

/** Opens the arrow named `arrowLabel` and presses its row named `rowLabel`. */
function pressArrowRow(arrowLabel: string, rowLabel: string): void {
  fireEvent.click(screen.getByRole("button", { name: arrowLabel }));
  fireEvent.click(screen.getByRole("menuitem", { name: rowLabel }));
}

/** Opens the `why not` line and then declines with it empty. */
function pressDeclineTwice(): void {
  const decline = screen.getByRole("button", { name: "Decline" });
  fireEvent.click(decline);
  fireEvent.click(decline);
}

/** Types into the open `why not` line. */
function typeWhyNot(text: string): void {
  fireEvent.change(screen.getByRole("textbox", { name: "why not" }), { target: { value: text } });
}

describe("what an answer sends", () => {
  it("sends plain approval and decline with distinct keys and no remembered rule", () => {
    const record = pendingRecord({ standingAllowOffered: false, projectScopeOffered: false });
    const requests = renderCard(record);
    expect(answerFaces()).toStrictEqual(["Decline", "Approve once"]);
    expect(screen.queryByRole("button", { name: "Other scopes for this rule" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Approve once" }));
    expect(requests).toHaveLength(1);
    expect(isAcceptedAnswer(requests[0])).toBe(true);
    expect(requests[0]).toStrictEqual({
      approvalRequestId: pendingRecord().id,
      decision: "approved",
      clientResolutionId: expect.any(String),
    });
    pressDeclineTwice();
    expect(requests).toHaveLength(2);
    expect(requests[1]).toStrictEqual({
      approvalRequestId: pendingRecord().id,
      decision: "rejected",
      clientResolutionId: expect.any(String),
    });
    expect(requests[0]?.clientResolutionId).not.toBe(requests[1]?.clientResolutionId);
  });
});

describe("Decline's why not line", () => {
  it("sends what is typed, trimmed, as the decline's reason on the second press", () => {
    const requests = renderCard(pendingRecord());
    fireEvent.click(screen.getByRole("button", { name: "Decline" }));
    typeWhyNot("  use the staging branch  ");
    fireEvent.click(screen.getByRole("button", { name: "Decline" }));
    expect(requests).toHaveLength(1);
    expect(requests[0]?.decision).toBe("rejected");
    expect(requests[0]?.declineReason).toBe("use the staging branch");
    expect(isAcceptedAnswer(requests[0])).toBe(true);
  });

  it("negative control: an empty or blank line sends a bare decline", () => {
    // An empty reason is one the contract refuses, so it must not be sent at all.
    const requests = renderCard(pendingRecord());
    fireEvent.click(screen.getByRole("button", { name: "Decline" }));
    typeWhyNot("   ");
    fireEvent.click(screen.getByRole("button", { name: "Decline" }));
    expect(requests).toHaveLength(1);
    expect(requests[0] && "declineReason" in requests[0]).toBe(false);
    expect(isAcceptedAnswer(requests[0])).toBe(true);
  });

  it("closes the line when the card moves on to the next ask, so its words never ride that one", () => {
    // The negative control is the second-press case above: on the same ask the line is kept.
    const requests: ApprovalResolveRequest[] = [];
    const answers = approvalAnswersFor(undefined);
    const cardFor = (id: string): React.ReactElement =>
      createElement(ApprovalCard, {
        record: pendingRecord({ id }),
        draft: answers.draftFor(id),
        isResolving: false,
        refusal: undefined,
        onResolve: (request: ApprovalResolveRequest) => requests.push(request),
      });
    const { rerender } = render(cardFor("3f6b1c2d-4e5f-4061-8273-9a4b5c6d7e8f"), {
      wrapper: LiveAnnouncerProvider,
    });
    fireEvent.click(screen.getByRole("button", { name: "Decline" }));
    typeWhyNot("not this file");

    rerender(cardFor("4a7c2d3e-5f60-4172-8384-0b5c6d7e8f90"));
    expect(screen.queryByRole("textbox", { name: "why not" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Decline" }));
    expect(requests).toHaveLength(0);
  });
});

describe("a press while the answer is in flight", () => {
  it("disables every answer and every arrow while this record's call is in flight", () => {
    renderCard(pendingRecord({ category: "networkAccess", subject: "api.example.com" }), true);
    const actions = screen.getByRole("toolbar", { name: "Answer this request" });
    const buttons = [...actions.querySelectorAll("button")];
    // Three faces and the two arrows.
    expect(buttons).toHaveLength(5);
    // A face is disabled outright; an arrow stays focusable so the keyboard still reaches its
    // name, and neither a press nor a key on it opens a menu.
    for (const button of buttons) {
      if (button.classList.contains("meridian-approval-card__arrow")) {
        expect(button.getAttribute("aria-disabled")).toBe("true");
        fireEvent.click(button);
        // The keys that open an enabled arrow's menu here.
        for (const key of ["ArrowDown", "ArrowUp"]) {
          fireEvent.keyDown(button, { key });
        }
        expect(screen.queryByRole("menu")).toBeNull();
      } else {
        expect(button.disabled).toBe(true);
      }
    }
  });
});

describe("the standing allow makes the rule its label names", () => {
  it("allows the ask's own subject for this session from its face", () => {
    const requests = renderCard(pendingRecord({ subject: "pnpm test" }));
    fireEvent.click(screen.getByRole("button", { name: "Always allow pnpm test this session" }));
    expect(requests[0]?.decision).toBe("approved");
    expect(requests[0]?.rememberedScope).toStrictEqual({
      kind: "session",
      pattern: "pnpm test",
      sense: "allow",
    });
    expect(isAcceptedAnswer(requests[0])).toBe(true);
  });

  it("allows it for the whole project from its arrow's second row", () => {
    const requests = renderCard(
      pendingRecord({ subject: "pnpm test --all", projectCommandPrefix: "pnpm test" }),
    );
    pressArrowRow(
      "Other scopes for this rule",
      "Always allow commands starting with pnpm test in this project",
    );
    expect(requests).toHaveLength(1);
    expect(requests[0]?.rememberedScope).toStrictEqual({
      kind: "project",
      pattern: "pnpm test",
      sense: "allow",
    });
    expect(isAcceptedAnswer(requests[0])).toBe(true);
  });

  it("carries no arrow where the project scope is not offered", () => {
    renderCard(pendingRecord({ projectScopeOffered: false }));
    expect(screen.queryByRole("button", { name: "Other scopes for this rule" })).toBeNull();
    // Negative control: the face itself stays.
    expect(answerFaces()).toContain("Always allow approval.ts this session");
  });
});

describe("a network ask's Decline can block the host", () => {
  it("blocks the host for this session from Decline's arrow", () => {
    const requests = renderCard(
      pendingRecord({ category: "networkAccess", subject: "api.example.com" }),
    );
    pressArrowRow("Other ways to decline", "Block api.example.com this session");
    expect(requests).toHaveLength(1);
    expect(requests[0]?.decision).toBe("rejected");
    expect(requests[0]?.rememberedScope).toStrictEqual({
      kind: "session",
      pattern: "api.example.com",
      sense: "block",
    });
    expect(isAcceptedAnswer(requests[0])).toBe(true);
  });

  it("blocks the host for the whole project from the arrow's second row, only where offered", () => {
    const requests = renderCard(
      pendingRecord({ category: "networkAccess", subject: "api.example.com" }),
    );
    pressArrowRow("Other ways to decline", "Block api.example.com in this project");
    expect(requests[0]?.decision).toBe("rejected");
    expect(requests[0]?.rememberedScope).toStrictEqual({
      kind: "project",
      pattern: "api.example.com",
      sense: "block",
    });
    expect(isAcceptedAnswer(requests[0])).toBe(true);
  });

  it("offers no project block where no project rule may be written", () => {
    renderCard(
      pendingRecord({
        category: "networkAccess",
        subject: "api.example.com",
        projectScopeOffered: false,
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Other ways to decline" }));
    expect(
      screen.queryByRole("menuitem", { name: "Block api.example.com in this project" }),
    ).toBeNull();
    // Negative control: the session block stays.
    expect(
      screen.getByRole("menuitem", { name: "Block api.example.com this session" }),
    ).toBeTruthy();
  });

  it("negative control: a file write's Decline keeps its single press", () => {
    renderCard(pendingRecord());
    expect(screen.queryByRole("button", { name: "Other ways to decline" })).toBeNull();
  });
});

it("moves approval focus with the owned arrows and leaves other keys available", () => {
  renderCard(pendingRecord());
  const actions = screen.getByRole("toolbar", { name: "Answer this request" });
  const decline = screen.getByRole("button", { name: "Decline" });
  const allow = screen.getByRole("button", { name: "Always allow approval.ts this session" });
  decline.focus();

  expect(fireEvent.keyDown(actions, { key: "ArrowDown" })).toBe(true);
  expect(document.activeElement).toBe(decline);
  fireEvent.keyDown(actions, { key: "ArrowLeft" });
  expect(document.activeElement).toBe(decline);
  expect(fireEvent.keyDown(actions, { key: "ArrowRight" })).toBe(false);
  expect(document.activeElement).toBe(allow);
  fireEvent.keyDown(actions, { key: "ArrowLeft" });
  expect(document.activeElement).toBe(decline);
});

const ALREADY_RESOLVED: Refusal = refuse(
  "approvals",
  "approval.alreadyResolved",
  "Answered elsewhere.",
);
const RETRYABLE: Refusal = refuse(
  "approvals",
  "approval.persistenceUnavailable",
  "Two answers raced.",
);

/** The palette's view of one record and one refusal against it. */
function rowsFor(refusalForRecord: Refusal): ApprovalCommandInput {
  const record = pendingRecord();
  return {
    pending: [record],
    resolvingApprovalIds: new Set<string>(),
    resolveRefusalByApprovalId: new Map([[record.id, refusalForRecord]]),
    resolve: () => undefined,
  };
}

describe("the palette withdraws exactly where the card does", () => {
  it("offers neither a card action nor a palette row once the request is settled", () => {
    // A `settled` refusal means the request was answered elsewhere.
    renderCard(pendingRecord(), false, ALREADY_RESOLVED);

    expect(screen.queryByRole("toolbar", { name: "Answer this request" })).toBeNull();
    expect(approvalCommandRows(rowsFor(ALREADY_RESOLVED))).toEqual([]);
  });

  it("negative control: both keep offering where the same act is still admissible", () => {
    // Withdrawing on every refusal would strand a person on a retryable failure.
    renderCard(pendingRecord(), false, RETRYABLE);

    expect(screen.queryByRole("toolbar", { name: "Answer this request" })).not.toBeNull();
    expect(approvalCommandRows(rowsFor(RETRYABLE)).map((row) => row.kind)).toEqual([
      "approve",
      "reject",
    ]);
  });
});

describe("the provider's reason line", () => {
  it("is drawn whole under the summary, and is absent where the ask carries none", () => {
    const reason = "asked because this command has not been allowed in this session";
    const action = { kind: "command", targets: ["pnpm install --frozen-lockfile"] };
    renderCard(pendingRecord({ action, reason }));

    const reasonLine = screen.getByText(reason);
    expect(reasonLine.previousElementSibling?.textContent).toBe("Shell command");
    cleanup();

    renderCard(pendingRecord({ action }));
    expect(screen.getByText("Shell command").nextElementSibling?.className).toBe(
      "meridian-approval-card__asked",
    );
    expect(document.querySelector(".meridian-approval-card__reason")).toBeNull();
  });
});
