import { CONNECTION_UNAVAILABLE_CODE } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { REOPEN_FAILED_FALLBACK } from "#renderer/services/transport/reopening-subscription.js";

/** A lost connection has one notice on the working line, shared by every shell. */
export function isLinkLoss(refusal: Refusal | undefined): boolean {
  return (
    refusal?.code === CONNECTION_UNAVAILABLE_CODE || refusal?.code === REOPEN_FAILED_FALLBACK.code
  );
}
