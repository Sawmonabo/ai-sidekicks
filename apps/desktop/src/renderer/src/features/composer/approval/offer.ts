// Whether one approval can still be answered, and the answer a press sends. The card and the
// palette row call these same functions so their offers cannot disagree. This reads only what
// the console already holds; whether the daemon accepts the decision reaches the card as a
// typed refusal.

import type {
  ApprovalDecision,
  ApprovalProjectionRow,
  ApprovalResolveRequest,
  RememberedScope,
} from "@ai-sidekicks/contracts/approval";

import type { RefusalCode } from "@ai-sidekicks/contracts/jsonrpc/refusal";
import { type Refusal } from "#renderer/lib/refusal/contract.js";

const SETTLED_ANSWERS: ReadonlySet<string> = new Set<RefusalCode>([
  "agent.intervention.idempotencyConflict",
  "agent.run.notFound",
  "session.notFound",
  "approval.alreadyResolved",
]);

/** A settled answer withdraws the controls even before the next projection arrives. */
export function isApprovalAnswerable(
  record: ApprovalProjectionRow,
  refusal: Refusal | undefined,
): boolean {
  if (record.state !== "pending") {
    return false;
  }
  return refusal === undefined || !SETTLED_ANSWERS.has(refusal.code);
}

/**
 * The answer one press sends. It names no `effectiveScope`, so the daemon applies the scope the
 * ask was raised with. Each press mints its own `clientResolutionId`, which the daemon echoes on
 * the resolution event. `rememberedScope` is present only on a press whose label names a rule,
 * and `declineReason` only on a decline whose `why not` line holds words, sent trimmed.
 */
export function approvalAnswer(
  record: ApprovalProjectionRow,
  decision: ApprovalDecision,
  rememberedScope: RememberedScope | undefined,
  declineReason?: string,
): ApprovalResolveRequest {
  const common = {
    approvalRequestId: record.id,
    clientResolutionId: crypto.randomUUID(),
    ...(rememberedScope === undefined ? {} : { rememberedScope }),
  };
  if (decision === "approved") {
    return { decision, ...common };
  }
  const reason = declineReason?.trim() ?? "";
  return { decision, ...common, ...(reason === "" ? {} : { declineReason: reason }) };
}
