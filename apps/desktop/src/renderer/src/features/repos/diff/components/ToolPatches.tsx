import { useCallback, useMemo, useState } from "react";
import type {
  TranscriptPatchListRequest,
  TranscriptPatchListResponse,
} from "@ai-sidekicks/contracts/transcript/operations";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import type { InlineCardPropsByKind } from "#renderer/registries/inline-cards/registry.js";
import {
  abandonedReadRefusal,
  callDaemon,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { diffChangeCounts, type DiffModel } from "../model.js";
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
  const [attempt, retry] = useState(0);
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
        if (isReadAbandoned(signal)) return { status: "refused", refusal: abandonedReadRefusal() };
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
  // Closing cancels an outstanding read. A completed patch and its counts stay with this call.
  type Reply = DaemonReply<DiffModel>;
  const { value: reply } = useSubjectRead<Reply, Reply | undefined>(
    read,
    String(attempt),
    (_key, signal): Promise<Reply> | undefined => (card.open && !reply ? read(signal) : undefined),
    { unsettled: () => undefined, settled: (answer) => answer },
    Number(card.open),
  );
  const files = reply?.status === "served" ? reply.value.files : undefined;
  const counts = useMemo(() => {
    if (
      !files?.length ||
      files.some((file) => file.patchUnavailable || file.binary || file.unreadable)
    )
      return undefined;
    return diffChangeCounts(files);
  }, [files]);
  if (!card.open) return card.renderChanges(null, counts);
  if (!reply)
    return card.renderChanges(<LoadingNotice clock={clock} placement="inline" title="Loading…" />);
  if (reply.status === "refused") {
    return card.renderChanges(
      <Nothing
        kind="error"
        placement="block"
        title="Couldn't load patch"
        action={<TryAgainButton word="Retry" onPress={() => retry((current) => current + 1)} />}
        attempt={reply.refusal}
      />,
    );
  }
  return card.renderChanges(
    <InlineDiffCard
      card={card}
      rowKey={rowKey}
      diff={{
        model: reply.value,
        openFileIndexes,
        onOpenFile: (index) => setOpenFileIndexes((held) => new Set(held).add(index)),
      }}
    />,
    counts,
  );
}
