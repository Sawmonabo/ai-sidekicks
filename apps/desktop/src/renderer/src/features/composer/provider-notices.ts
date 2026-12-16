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

/** Session notices that stay above the composer even when a turn is idle. */
export function providerNotices(events: readonly ProjectedSessionEvent[]): {
  readonly warnings: readonly ProviderWarning[];
  readonly update: ProviderUpdate | undefined;
} {
  const warnings: ProviderWarning[] = [];
  let update: ProviderUpdate | undefined;
  for (const event of events) {
    const notice = payloadOf(event, "session.notice.posted");
    if (notice?.kind === "providerWarning") {
      warnings.push({ notice, timestamp: event.occurredAt, id: event.id });
    } else if (notice?.kind === "providerUpdated") {
      update = notice;
    }
  }
  return { warnings, update };
}

type ProviderUpdate = Extract<SessionNoticePostedPayload, { kind: "providerUpdated" }>;
