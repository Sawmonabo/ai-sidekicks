import type { SessionContextCompactedPayload } from "@ai-sidekicks/contracts/event/usage";
import { COMPACTION_LABEL } from "@ai-sidekicks/contracts/transcript/search";
import { compactionDetails } from "#renderer/lib/compaction.js";
import type { SessionProviderStatusReportedPayload } from "@ai-sidekicks/contracts/session/events";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import type { SystemMessageContent } from "./content.js";

/** Only prompts that started a provider turn belong in the conversation. */
export function providerPrompt(row: ProjectedTranscriptRow): SystemMessageContent | undefined {
  const { status, detail } = row.payload as unknown as SessionProviderStatusReportedPayload;
  if (detail === undefined) return undefined;
  switch (status) {
    case "scheduled":
      return { label: "Scheduled prompt", detail };
    case "monitor":
      return { label: "Monitor event", detail };
    default:
      return undefined;
  }
}

/** Include counts and duration only when reported by this conversation. */
export function providerCompaction(row: ProjectedTranscriptRow): SystemMessageContent {
  const event = row.payload as unknown as SessionContextCompactedPayload;
  const detail = compactionDetails(event);
  return {
    label: detail ? `${COMPACTION_LABEL} · ${detail}` : COMPACTION_LABEL,
    summary: event.summary,
  };
}
