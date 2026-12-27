// Whether one approval can still be answered, and the answer a press sends. The card and the
// palette row call these same functions so their offers cannot disagree. This reads only what
// the console already holds; whether the daemon accepts the decision reaches the card as a
// typed refusal.

import {
  APPROVAL_ALREADY_RESOLVED_CODE,
  APPROVAL_NOT_FOUND_CODE,
  APPROVAL_REQUEST_CANCELED_CODE,
  APPROVAL_RULE_NOT_KEPT_CODE,
  type ApprovalDecision,
  type ApprovalEditFollowUp,
  type ApprovalProjectionRow,
  type ApprovalResolveRequest,
  type RememberedScope,
} from "@ai-sidekicks/contracts/approval";

import type { Refusal } from "#renderer/lib/refusal/contract.js";

/** A card can hold a correction and an optional explanation independently. */
export interface AnswerText {
  readonly declineReason?: string;
  readonly editedAction?: string;
}

/** The service advertises a single correctable subject. For a search, the
 * pattern stays fixed and the directory is the second target. */
export function editableTarget(record: ApprovalProjectionRow): string | undefined {
  const { action } = record;
  if (
    record.state !== "pending" ||
    record.holder.kind !== "run" ||
    record.resourceDescriptor["editable"] !== true ||
    action === undefined
  )
    return undefined;
  switch (action.kind) {
    case "command":
    case "fileChange":
    case "fileRead":
      return action.targets.length === 1 ? action.targets[0] : undefined;
    case "search":
      return action.targets.length === 2 ? action.targets[1] : undefined;
    case "commandInput":
    case "network":
    case "tool":
      return undefined;
  }
}

/** A cleared field must never approve the original command or path. */
export function canApproveOnce(text: AnswerText | undefined): boolean {
  const value = text?.editedAction;
  return value === undefined || (value.trim() !== "" && !value.includes("\0"));
}

/** The person can request an edit even when the new call needs its own permission. */
export function oneTimeAnswerLabel(
  record: ApprovalProjectionRow,
  text: AnswerText | undefined,
): string {
  return text?.editedAction !== undefined &&
    record.resourceDescriptor["editFollowUp"] === ("checkAgain" satisfies ApprovalEditFollowUp)
    ? "Request change"
    : "Approve once";
}

/** A missing, canceled or previously answered ask is closed. A failed rule still took the answer. */
export function isSettledAnswer({ code }: Refusal): boolean {
  return (
    code === APPROVAL_ALREADY_RESOLVED_CODE ||
    code === APPROVAL_NOT_FOUND_CODE ||
    code === APPROVAL_REQUEST_CANCELED_CODE ||
    code === APPROVAL_RULE_NOT_KEPT_CODE
  );
}

/** A settled answer withdraws the controls even before the next projection arrives. */
export function isApprovalAnswerable(
  record: ApprovalProjectionRow,
  refusal: Refusal | undefined,
): boolean {
  if (record.state !== "pending") {
    return false;
  }
  return refusal === undefined || !isSettledAnswer(refusal);
}

/**
 * The answer one press sends. It names no `effectiveScope`, so the daemon applies the scope the
 * ask was raised with. Each press mints its own `clientResolutionId`, which the daemon echoes on
 * the resolution event. `rememberedScope` is present only on a press whose label names a rule,
 * and `declineReason` only on a decline whose `why not` line holds words, sent trimmed.
 * A correction preserves the exact input and can only apply to a one-time approval.
 */
export function approvalAnswer(
  record: ApprovalProjectionRow,
  decision: ApprovalDecision,
  rememberedScope: RememberedScope | undefined,
  text?: AnswerText,
  terminal?: ApprovalProjectionRow["terminal"],
): ApprovalResolveRequest | undefined {
  const edit = text?.editedAction;
  if (
    decision === "approved" &&
    edit !== undefined &&
    (rememberedScope !== undefined || !canApproveOnce(text) || editableTarget(record) === undefined)
  )
    return undefined;
  const common = {
    approvalRequestId: record.id,
    clientResolutionId: crypto.randomUUID(),
    ...(rememberedScope === undefined ? {} : { rememberedScope }),
  };
  if (decision === "approved") {
    if (terminal?.action !== record.terminal?.action || (terminal && rememberedScope))
      return undefined;
    return {
      ...(terminal && { terminal }),
      decision,
      ...common,
      ...(edit !== undefined && edit !== editableTarget(record) && { editedAction: edit }),
    };
  }
  const reason = text?.declineReason?.trim() ?? "";
  return { decision, ...common, ...(reason === "" ? {} : { declineReason: reason }) };
}
