import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import { useEffect, useState } from "react";
import type {
  DaemonRetentionBounds,
  DaemonRetentionReadResponse,
  DaemonRetentionUpdateRequest,
} from "@ai-sidekicks/contracts/daemon/retention";

import { RETENTION_STREAM } from "#shared/daemon/streams.js";
import { ReadRetries, type RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";

/** Read bounds from the live feed. Count eligible sessions only when deletion is requested. */
export function useRetention(): RetentionControls {
  const owner = useOwnerWindow();
  const bridge = usePlatformBridge();
  const clock = useClock();
  const [bounds, setBounds] = useState<DaemonRetentionBounds>();
  const [feedFailure, setFeedFailure] = useState<{
    refusal: Refusal;
    standing: RetryStanding | undefined;
  }>();
  const [revision, setRevision] = useState(0);
  const [pending, setPending] = useState<RetentionControls["pending"]>();
  const [saveFailure, setSaveFailure] = useState<RetentionSaveFailure>();
  const [failure, setFailure] = useState<Refusal>();
  const [preview, setPreview] = useState<DaemonRetentionReadResponse>();
  const [receipt, setReceipt] = useState<string>();

  useEffect(() => {
    const retries = new ReadRetries(clock);
    return openReopeningSubscription<DaemonRetentionBounds>({
      signal: bridge.transportReconnect,
      clock,
      retries,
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
          setFeedFailure({ refusal, standing: retries.standing });
          setPreview(undefined);
        } else {
          // Only a frame confirms the bounds. Keep edits paused until it arrives.
          setFeedFailure((previous) => previous && { ...previous, standing: undefined });
        }
      },
    });
  }, [bridge, clock, revision]);

  function begin(operation: NonNullable<typeof pending>): void {
    setFailure(undefined);
    setSaveFailure(undefined);
    setReceipt(undefined);
    setPreview(undefined);
    setPending(operation);
  }

  async function save(change: DaemonRetentionUpdateRequest): Promise<void> {
    begin("save");
    const reply = await pendingSaves.setting(
      callDaemon(bridge, "daemon.retention.update", change),
      (reply) => reply.status === "served",
      owner,
    );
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
    feedFailure: feedFailure?.refusal,
    retry:
      feedFailure?.standing === "spent"
        ? () => {
            setFeedFailure({ ...feedFailure, standing: undefined });
            setRevision((current) => current + 1);
          }
        : undefined,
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

interface RetentionSaveFailure {
  readonly change: DaemonRetentionUpdateRequest;
  readonly refusal: Refusal;
}

interface RetentionControls {
  readonly bounds: DaemonRetentionBounds | undefined;
  readonly feedFailure: Refusal | undefined;
  readonly retry: (() => void) | undefined;
  readonly pending: "save" | "preview" | "purge" | undefined;
  readonly saveFailure: RetentionSaveFailure | undefined;
  readonly failure: Refusal | undefined;
  readonly receipt: string | undefined;
  readonly preview: DaemonRetentionReadResponse["purge"] | undefined;
  readonly save: (change: DaemonRetentionUpdateRequest) => Promise<void>;
  readonly ask: () => Promise<void>;
  readonly purge: () => Promise<void>;
  readonly cancel: () => void;
}
