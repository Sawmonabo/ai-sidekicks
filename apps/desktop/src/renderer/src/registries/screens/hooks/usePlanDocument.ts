import type { ArtifactManifest } from "@ai-sidekicks/contracts/artifacts/manifest";
import type { PlanProposedPayload } from "@ai-sidekicks/contracts/plan";

import type { PlanDocumentProps } from "#renderer/components/PlanDocument/PlanDocument.js";
import { useCodeSpanReader } from "#renderer/services/highlight/hooks/useCodeSpanReader.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { quotedQuestion } from "#renderer/store/session/events/question-reading.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useRelatedSession } from "./useRelatedSessions.js";

/** Follow the planning session's address and quote into the session showing the plan. */
export function usePlanDocument(
  session: SessionStore,
  source: ArtifactManifest | PlanProposedPayload,
): Omit<PlanDocumentProps, "text"> {
  const metadata = "metadata" in source ? source.metadata : undefined;
  const parent = metadata?.["sourceSessionId"];
  const { title, open } = useRelatedSession(
    session.sessionId,
    typeof parent === "string" ? parent : undefined,
  );
  const file = "metadata" in source ? source.metadata["fileName"] : source.planFilePath;
  return {
    clock: useClock(),
    codeSpanReader: useCodeSpanReader(),
    planFilePath: typeof file === "string" ? file : undefined,
    from:
      typeof parent === "string"
        ? {
            title: title ?? "Planning session",
            open,
          }
        : undefined,
    onQuote: (text) => {
      void session.composerRequests.appendToDraft(quotedQuestion(text));
    },
  };
}
