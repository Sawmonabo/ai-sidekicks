import type { ArtifactManifest } from "@ai-sidekicks/contracts/artifacts/manifest";
import type { PlanProposedPayload } from "@ai-sidekicks/contracts/plan";

import type { PlanDocumentProps } from "#renderer/components/PlanDocument/PlanDocument.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { useCodeSpanReader } from "#renderer/services/highlight/hooks/useCodeSpanReader.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { listedSessionName } from "#renderer/store/session/directory/display-title.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { quotedQuestion } from "#renderer/store/session/events/question-reading.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useSessionDestinations } from "./useSessionDestinations.js";

/** Resolve a plan's footer against this window's directory and quote into its own session. */
export function usePlanDocument(
  session: SessionStore,
  source: ArtifactManifest | PlanProposedPayload,
): Omit<PlanDocumentProps, "text"> {
  const destinations = useSessionDestinations();
  const metadata = "metadata" in source ? source.metadata : undefined;
  const parent = metadata?.["sourceSessionId"];
  const directory = useSessionDirectory(
    sessionDirectoryFeedFor(usePlatformBridge()),
    typeof parent === "string",
  );
  const title = typeof parent === "string" ? listedSessionName(directory, parent) : undefined;
  const file = "metadata" in source ? source.metadata["fileName"] : source.planFilePath;
  return {
    clock: useClock(),
    codeSpanReader: useCodeSpanReader(),
    planFilePath: typeof file === "string" ? file : undefined,
    from:
      typeof parent === "string"
        ? {
            title: title ?? "Planning session",
            open: title === undefined ? undefined : () => destinations.openSession(parent),
          }
        : undefined,
    onQuote: (text) => {
      void session.composerRequests.appendToDraft(quotedQuestion(text));
    },
  };
}
