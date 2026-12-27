// The approval card's acts as palette rows, `Approve once · <subject>` and `Decline · <subject>`,
// named by the subject the card's own answers name and never by an id. Each sends
// the same answer its on-screen control does with no remembered rule (a rule is made only by the
// press whose label names it), and each reading the card's own offer rule, so the palette cannot
// offer an act the card has withdrawn. A record with a resolve in flight contributes no rows.

import type {
  ApprovalProjectionRow,
  ApprovalResolveRequest,
} from "@ai-sidekicks/contracts/approval";

import { approvalSubject } from "#renderer/lib/approval-vocabulary.js";
import { type Refusal } from "#renderer/lib/refusal/contract.js";
import type { ApprovalDraft } from "../answers.js";
import {
  approvalAnswer,
  canApproveOnce,
  isApprovalAnswerable,
  oneTimeAnswerLabel,
} from "../offer.js";

/** The owner these rows are contributed under. */
export const APPROVAL_COMMAND_OWNER = "approval-card";

/** One contributed row: which act, against which record. */
export interface ApprovalCommandRow {
  readonly kind: "approve" | "reject";
  /** The record answered. */
  readonly record: ApprovalProjectionRow;
  /** The answer's own name, which the title follows with the record's subject. */
  readonly name: string;
  readonly title: string;
}

/** What the rows act on, read at invoke time rather than captured. */
export interface ApprovalCommandInput {
  /** A scratch composer is mounted on a different route from the session it answers. */
  readonly sessionId?: string | undefined;
  readonly holdFailure?: (id: string, dismiss: () => void) => () => void;
  /** The records waiting on a decision, exactly as the pending list renders them. */
  readonly pending: readonly ApprovalProjectionRow[];
  /** Records with a resolve in flight. Their controls are disabled, so no row. */
  readonly resolvingApprovalIds: ReadonlySet<string>;
  /**
   * The refusal each record's own resolve last answered with, as the card list receives it. A
   * settled refusal takes the card's buttons off, so its rows go with them.
   */
  readonly resolveRefusalByApprovalId: ReadonlyMap<string, Refusal>;
  readonly resolve: (request: ApprovalResolveRequest) => Promise<void> | void;
  readonly draftFor?: (id: string) => ApprovalDraft;
}

/** A stable id for one answer on one ask. */
export function approvalCommandId(id: string, kind: ApprovalCommandRow["kind"]): string {
  return `approvals.${kind}.${id}`;
}

/**
 * The rows the card offers right now, each titled by the record's subject; category and requester
 * ride the keywords so a row is findable by what the card says.
 */
export function approvalCommandRows(input: ApprovalCommandInput): readonly ApprovalCommandRow[] {
  const rows: ApprovalCommandRow[] = [];
  for (const record of input.pending) {
    if (!offersAnAnswer(record, input)) {
      continue;
    }
    // Terminal approval requires the visible target and action on its card.
    const text = input.draftFor?.(record.id).read();
    if (!record.terminal && canApproveOnce(text)) {
      rows.push(answerRow("approve", oneTimeAnswerLabel(record, text), record));
    }
    rows.push(answerRow("reject", "Decline", record));
  }
  return rows;
}

/**
 * Performs one contributed act. A record the read does not return as pending is not answered,
 * so a press that lands before the row leaves the palette does nothing.
 */
export function performApprovalCommand(
  row: ApprovalCommandRow,
  input: ApprovalCommandInput,
): Promise<void> | void {
  const recordId = row.record.id;
  const live = input.pending.find((candidate) => candidate.id === recordId);
  // Re-read at invoke time: a settled refusal can land between contribution and the key press.
  if (live === undefined || !offersAnAnswer(live, input)) {
    return;
  }
  const request = approvalAnswer(
    live,
    row.kind === "approve" ? "approved" : "rejected",
    undefined,
    input.draftFor?.(live.id).read(),
  );
  if (request !== undefined) return input.resolve(request);
}

function answerRow(
  kind: ApprovalCommandRow["kind"],
  name: string,
  record: ApprovalProjectionRow,
): ApprovalCommandRow {
  return { kind, record, name, title: `${name} · ${approvalSubject(record)}` };
}

/**
 * Whether this record's two answers are offered on the card and in the palette. A resolve in
 * flight disables the card's buttons, so it offers no row; the rest is the card's own reading.
 */
function offersAnAnswer(record: ApprovalProjectionRow, input: ApprovalCommandInput): boolean {
  if (input.resolvingApprovalIds.has(record.id)) {
    return false;
  }
  return isApprovalAnswerable(record, input.resolveRefusalByApprovalId.get(record.id));
}
