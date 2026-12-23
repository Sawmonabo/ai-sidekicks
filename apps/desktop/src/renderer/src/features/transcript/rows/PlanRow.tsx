import { useCallback } from "react";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { ArtifactManifest } from "@ai-sidekicks/contracts/artifacts/manifest";
import type { PlanProposedPayload } from "@ai-sidekicks/contracts/plan";

import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { PlanDocument } from "#renderer/components/PlanDocument/PlanDocument.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { joinIntoPieces } from "#renderer/lib/text/pieces.js";
import { usePlanDocument } from "#renderer/registries/screens/hooks/usePlanDocument.js";
import { readStoredPlan } from "#renderer/services/artifacts/plan.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { TranscriptRowLayout } from "../components/TranscriptRowLayout/TranscriptRowLayout.js";
import { replyClipboardContent } from "../copy/clipboard-flavors.js";
import { COPY_FLAVOR_ATTRIBUTE } from "../copy/conversation-selection.js";

/** A finished plan has its own reply stamp and copies the Markdown as written. */
export function PlanRow({
  source,
  text,
  session,
  timestamp,
}: PlanRowProps & {
  readonly text: string;
  readonly source: PlanProposedPayload | ArtifactManifest;
}): React.JSX.Element {
  const plan = usePlanDocument(session, source);
  const copy = useClipboardCopy(() => replyClipboardContent(joinIntoPieces([text])));
  return (
    <TranscriptRowLayout
      agentHueStep={-1}
      occurredAtIso={timestamp}
      isFullWidth
      timePlacement="footer"
      footerVisibility="always"
      footer={
        <span className="meridian-transcript-row-layout__revealed">
          <CopyButton label="Copy" clipboardCopy={copy} />
        </span>
      }
    >
      <div {...{ [COPY_FLAVOR_ATTRIBUTE]: "markdown" }}>
        <PlanDocument text={text} {...plan} />
      </div>
    </TranscriptRowLayout>
  );
}

/** The seed shown below the opening message comes from the fresh session's own copy. */
export function SeedPlan({
  artifactId,
  ...props
}: PlanRowProps & { readonly artifactId: ArtifactId }): React.JSX.Element {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const read = useCallback(
    (signal: AbortSignal) =>
      readStoredPlan(
        (params) => callDaemon(bridge, "artifact.read", params, { signal }),
        artifactId,
      ),
    [artifactId, bridge],
  );
  const { reply, retry } = useDaemonRead(read);
  if (!reply) return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
  if (reply.status === "refused") {
    return (
      <InlineRefusal
        code={reply.refusal.code}
        detail={refusedActWords("load the plan", reply.refusal)}
        attempt={reply.refusal}
        onTryAgain={retry}
      />
    );
  }
  return reply.value.kind === "unavailable" ? (
    <p>Couldn't read the plan</p>
  ) : (
    <PlanRow {...props} source={reply.value.manifest} text={reply.value.text} />
  );
}

interface PlanRowProps {
  readonly session: SessionStore;
  readonly timestamp: string;
}
