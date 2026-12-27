import type { SessionNoticePostedPayload } from "@ai-sidekicks/contracts/session/controls/events";
import {
  payloadOf,
  type ProjectedSessionEvent,
} from "#renderer/store/session/entities/vocabulary.js";

/** One distinct warning in the order the provider last issued it. */
export interface ProviderWarning {
  readonly notice: Extract<SessionNoticePostedPayload, { kind: "providerWarning" }>;
  readonly timestamp: string;
  readonly id: string;
}

/** Distinct provider warnings stay above the composer while a turn is idle. */
export function providerWarnings(
  events: readonly ProjectedSessionEvent[],
): readonly ProviderWarning[] {
  const warnings: ProviderWarning[] = [];
  for (const event of events) {
    const notice = payloadOf(event, "session.notice.posted");
    if (notice?.kind === "providerWarning") {
      warnings.push({ notice, timestamp: event.occurredAt, id: event.id });
    }
  }
  return warnings;
}
