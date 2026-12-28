import { useState } from "react";

import type { InlineRefusalProps } from "#renderer/components/Refusal/InlineRefusal.js";
import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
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
  readonly refresh: (() => void) | undefined;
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

/** Keep a refused edit beside its own setting until it changes or the user tries again. */
export function useRuntimeSetting<Field extends keyof DaemonConfig>(
  config: RuntimeConfig,
  field: Field,
): {
  readonly save: (change: SettingChange<Field>) => Promise<boolean>;
  readonly failure: SettingFailure<Field> | undefined;
  readonly discardRefusal: (() => void) | undefined;
  readonly refusal: InlineRefusalProps | undefined;
} {
  const saved = config.value?.[field];
  const [failure, setFailure] = useState<SettingFailure<Field>>();
  // Another control's save returns the full config, possibly with a newer value here.
  if (failure && failure.saved !== saved) setFailure(undefined);

  async function save(change: SettingChange<Field>): Promise<boolean> {
    const accepted = await config.save(change, (refusal) => {
      setFailure({ saved, change, refusal });
    });
    if (accepted) setFailure(undefined);
    return accepted;
  }

  return {
    save,
    failure,
    discardRefusal: failure && (() => setFailure(undefined)),
    refusal: failure && {
      code: failure.refusal.code,
      detail: refusedActWords("save", failure.refusal),
      attempt: failure.refusal,
      isQuiet: config.pending !== undefined,
      onTryAgain: config.pending === undefined ? () => void save(failure.change) : undefined,
    },
  };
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

type SettingChange<Field extends keyof DaemonConfig> = Extract<
  DaemonConfigUpdateRequest,
  Record<Field, unknown>
>;

interface SettingFailure<Field extends keyof DaemonConfig> {
  readonly saved: DaemonConfig[Field] | undefined;
  readonly change: SettingChange<Field>;
  readonly refusal: Refusal;
}

function useRuntimeResource<Reading, Change>(
  read: (signal: AbortSignal) => Promise<DaemonReply<Reading>>,
  write: (change: Change) => Promise<DaemonReply<Reading>>,
): RuntimeResource<Reading, Change> {
  const bridge = usePlatformBridge();
  const latch = useGenerationLatch();
  const [pending, setPending] = useState<Change>();
  const [failure, setFailure] = useState<Refusal>();
  const {
    reply: value,
    publish,
    refresh,
    retry,
  } = useDaemonRead(read, 0, { subject: bridge, key: "runtime" });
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
    refresh:
      value?.status === "served"
        ? () => {
            if (pending === undefined) {
              setFailure(undefined);
              refresh();
            }
          }
        : retry,
    save,
  };
}
