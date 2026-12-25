import { useState } from "react";

import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type {
  DaemonConfig,
  DaemonConfigUpdateRequest,
  DaemonPackageCacheReading,
  PackageCacheClearTarget,
} from "@ai-sidekicks/contracts/daemon/config";

/** A Runtime reading and the one action that may replace it with the service's answer. */
export interface RuntimeResource<Reading, Change> {
  readonly value?: Reading | undefined;
  readonly refusal?: Refusal | undefined;
  readonly pending?: Change | undefined;
  readonly isReading: boolean;
  readonly refresh: () => void;
  /** A control with its own refusal row can claim the failure of this press. */
  readonly save: (change: Change, onRefused?: (failure: Refusal) => void) => Promise<boolean>;
}

/** The one configuration shared by the page's cache, limits and diagnostics controls. */
export type RuntimeConfig = RuntimeResource<DaemonConfig, DaemonConfigUpdateRequest>;

/** Reads and edits one setting at a time, keeping the complete answer from each write. */
export function useRuntimeConfig(): RuntimeConfig {
  const bridge = usePlatformBridge();
  return useRuntimeResource<DaemonConfig, DaemonConfigUpdateRequest>(
    (signal) => callDaemon(bridge, "daemon.config.read", {}, { signal }),
    (change) => callDaemon(bridge, "daemon.config.update", change),
  );
}

/** Reads usage on demand. A clear answers with a fresh reading of both caches. */
export function usePackageCache(): RuntimeResource<
  DaemonPackageCacheReading,
  PackageCacheClearTarget
> {
  const bridge = usePlatformBridge();
  return useRuntimeResource<DaemonPackageCacheReading, PackageCacheClearTarget>(
    (signal) => callDaemon(bridge, "daemon.packageCache.list", {}, { signal }),
    (cache) => callDaemon(bridge, "daemon.packageCache.clear", { cache }),
  );
}

function useRuntimeResource<Reading, Change>(
  read: (signal: AbortSignal) => Promise<DaemonReply<Reading>>,
  write: (change: Change) => Promise<DaemonReply<Reading>>,
): RuntimeResource<Reading, Change> {
  const bridge = usePlatformBridge();
  const latch = useGenerationLatch();
  const [revision, setRevision] = useState(0);
  const [pending, setPending] = useState<Change>();
  const [failure, setFailure] = useState<Refusal>();
  const { value, publish } = useSubjectRead<DaemonReply<Reading>, DaemonReply<Reading> | undefined>(
    bridge,
    String(revision),
    (_, signal) => read(signal),
    { unsettled: () => undefined, settled: (answer) => answer },
  );
  async function save(change: Change, onRefused?: (failure: Refusal) => void): Promise<boolean> {
    if (value?.status !== "served") return false;
    const claim = latch.claim(bridge, "save");
    if (!claim) return false;
    setPending(change);
    setFailure(undefined);
    try {
      const reply = await write(change);
      return (
        claim.settle(() => {
          setPending(undefined);
          if (reply.status === "served") publish(reply);
          else (onRefused ?? setFailure)(reply.refusal);
        }) && reply.status === "served"
      );
    } finally {
      claim.release();
    }
  }
  return {
    value: value?.status === "served" ? value.value : undefined,
    refusal: value?.status === "refused" ? value.refusal : failure,
    pending,
    isReading: value === undefined,
    refresh: () => {
      if (pending === undefined) {
        setFailure(undefined);
        setRevision((current) => current + 1);
      }
    },
    save,
  };
}
