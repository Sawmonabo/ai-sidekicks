import { useCallback, useEffect, useLayoutEffect, useMemo, useState } from "react";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import {
  FOLDED_PATCH_COUNTS,
  type InlineCardPropsByKind,
} from "#renderer/registries/inline-cards/registry.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { ToolPatchReads } from "../tool-patches.js";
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
  const { sessionId, toolCallId, rowId, held, measurement } = card;
  const bridge = usePlatformBridge();
  const clock = useClock();
  const patches = useMemo(() => ToolPatchReads.of(held), [held]);
  const openFiles = useSubjectScopedState(patches, rowId, () => patches.openFiles(rowId));
  const [attempt, retry] = useState(0);
  type Reply = DaemonReply<DiffModel>;
  const read = useCallback(
    (signal: AbortSignal, retained: Reply | undefined) =>
      patches.read(bridge, { sessionId, toolCallId, rowId }, signal, retained),
    [patches, bridge, sessionId, toolCallId, rowId],
  );
  // Closing cancels an outstanding read. A completed patch and its counts stay with this call.
  const { value: reply } = useSubjectRead<Reply, Reply | undefined>(
    read,
    String(attempt),
    (_key, signal): Promise<Reply> | undefined =>
      (card.open && !reply) || reply?.status === "served" ? read(signal, reply) : undefined,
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
  const folded = held?.valueOf(FOLDED_PATCH_COUNTS, () => new Map());
  useLayoutEffect(() => {
    if (!folded || measurement) return;
    if (card.open) folded.delete(rowId);
    else if (counts) folded.set(rowId, counts);
  }, [card.open, counts, folded, measurement, rowId]);
  useEffect(() => {
    if (measurement && reply?.status === "refused") {
      measurement.fail(new RefusalError(reply.refusal));
    }
  }, [measurement, reply]);
  if (measurement && reply?.status !== "served") return <></>;
  if (!card.open) return card.renderChanges(null, counts ?? folded?.get(rowId));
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
      counts={counts}
      diff={{
        model: reply.value,
        openFileIndexes: measurement?.openFiles ?? openFiles.value,
        onOpenFile: (index) => openFiles.publish(patches.openFile(rowId, index)),
      }}
    />,
    counts,
  );
}
