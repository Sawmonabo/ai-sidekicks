import { useCallback, useState } from "react";
import type {
  TranscriptPatchListRequest,
  TranscriptPatchListResponse,
} from "@ai-sidekicks/contracts/transcript/operations";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { InlineCardPropsByKind } from "#renderer/registries/inline-cards/registry.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { DiffModel } from "../model.js";
import { InlineDiffCard } from "./InlineDiffCard.js";

/** The complete result of a file change, including files that did not fit the row's body. */
export function ToolPatches({
  card,
  rowKey,
}: {
  readonly card: InlineCardPropsByKind["patches"];
  readonly rowKey: string;
}): React.JSX.Element {
  const { sessionId, toolCallId } = card;
  const bridge = usePlatformBridge();
  const clock = useClock();
  const [openFileIndexes, setOpenFileIndexes] = useState<ReadonlySet<number>>(() => new Set());
  const read = useCallback(
    async (signal: AbortSignal): Promise<DaemonReply<DiffModel>> => {
      const pages: TranscriptPatchListResponse[] = [];
      let request: TranscriptPatchListRequest = { sessionId, toolCallId };
      for (;;) {
        const reply = await callDaemon(bridge, "transcript.patch.list", request, { signal });
        if (reply.status === "refused") return reply;
        pages.push(reply.value);
        if (!reply.value.next) break;
        request = { sessionId, toolCallId, cursor: reply.value.next };
      }
      try {
        const { diffModelFromPatchList } = await import("../read-model.js");
        return {
          status: "served",
          value: diffModelFromPatchList(pages, { baseRef: "Before", headRef: "After" }),
        };
      } catch (error) {
        return { status: "refused", refusal: coerceToRefusal(error, "patches") };
      }
    },
    [bridge, sessionId, toolCallId],
  );
  const { reply, retry } = useDaemonRead(read);
  if (!reply) return <LoadingNotice clock={clock} placement="inline" title="Loading…" />;
  if (reply.status === "refused") {
    return (
      <Nothing
        kind="error"
        placement="block"
        title="Couldn't load changes"
        action={<TryAgainButton onPress={retry} />}
        attempt={reply.refusal}
      />
    );
  }
  return (
    <InlineDiffCard
      card={card}
      rowKey={rowKey}
      diff={{
        model: reply.value,
        openFileIndexes,
        onOpenFile: (index) => setOpenFileIndexes((held) => new Set(held).add(index)),
      }}
    />
  );
}
