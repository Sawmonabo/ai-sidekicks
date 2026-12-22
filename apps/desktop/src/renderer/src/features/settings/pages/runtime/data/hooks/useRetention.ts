import { useEffect, useState } from "react";
import type {
  DaemonRetentionBounds,
  DaemonRetentionReadResponse,
  DaemonRetentionUpdateRequest,
} from "@ai-sidekicks/contracts/daemon/retention";

import { RETENTION_STREAM } from "#shared/daemon/streams.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";

/** Read bounds from the live feed. Count eligible sessions only when deletion is requested. */
export function useRetention() {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const [bounds, setBounds] = useState<DaemonRetentionBounds>();
  const [feedFailure, setFeedFailure] = useState<Refusal>();
  const [revision, setRevision] = useState(0);
  const [pending, setPending] = useState<"save" | "preview" | "purge">();
  const [saveFailure, setSaveFailure] = useState<{
    readonly change: DaemonRetentionUpdateRequest;
    readonly refusal: Refusal;
  }>();
  const [failure, setFailure] = useState<Refusal>();
  const [preview, setPreview] = useState<DaemonRetentionReadResponse>();
  const [receipt, setReceipt] = useState<string>();

  useEffect(
    () =>
      openReopeningSubscription<DaemonRetentionBounds>({
        signal: bridge.transportReconnect,
        clock,
        retries: new ReadRetries(clock),
        subject: RETENTION_STREAM,
        firstOpenFailure: "refuseAndRetry",
        open: (deliver, onEnded) => bridge.daemon.subscribe(RETENTION_STREAM, {}, deliver, onEnded),
        onFrame: (value) => {
          setBounds(value);
          setFeedFailure(undefined);
          setPreview(undefined);
        },
        onReopenRefusal: (refusal) => {
          if (refusal !== undefined) {
            setFeedFailure(refusal);
            setPreview(undefined);
          }
        },
      }),
    [bridge, clock, revision],
  );

  function begin(operation: NonNullable<typeof pending>): void {
    setFailure(undefined);
    setSaveFailure(undefined);
    setReceipt(undefined);
    setPreview(undefined);
    setPending(operation);
  }

  async function save(change: DaemonRetentionUpdateRequest): Promise<void> {
    begin("save");
    const reply = await callDaemon(bridge, "daemon.retention.update", change);
    setPending(undefined);
    if (reply.status === "refused") setSaveFailure({ change, refusal: reply.refusal });
    else setBounds(reply.value);
  }

  async function ask(): Promise<void> {
    begin("preview");
    const reply = await callDaemon(bridge, "daemon.retention.read", {});
    setPending(undefined);
    if (reply.status === "refused") {
      setFailure(reply.refusal);
    } else if (reply.value.purge.archivedSessionCount === 0) {
      setReceipt("No sessions are old enough to delete.");
    } else {
      setPreview(reply.value);
    }
  }

  async function purge(): Promise<void> {
    if (preview === undefined || pending !== undefined) return;
    begin("purge");
    const reply = await callDaemon(bridge, "daemon.retention.purge", {
      cutoffAt: preview.purge.cutoffAt,
    });
    setPending(undefined);
    if (reply.status === "refused") {
      setFailure(reply.refusal);
    } else {
      const count = reply.value.deletedSessionCount;
      setReceipt(`Deleted ${formatCount(count)} ${count === 1 ? "session" : "sessions"}.`);
    }
  }

  return {
    bounds,
    feedFailure,
    retry: () => setRevision((current) => current + 1),
    pending,
    saveFailure,
    failure,
    receipt,
    preview: preview?.keepSessionsDays === bounds?.keepSessionsDays ? preview?.purge : undefined,
    save,
    ask,
    purge,
    cancel: () => setPreview(undefined),
  };
}
