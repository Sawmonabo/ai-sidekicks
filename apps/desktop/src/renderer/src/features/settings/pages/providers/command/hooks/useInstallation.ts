import { useEffect, useState } from "react";
import type { ProviderPlaceRequest } from "@ai-sidekicks/contracts/provider/settings";
import type { CommandJob, Progress } from "#renderer/services/daemon/installation.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** Reconcile the last outcome on reconnect. A start reply only acknowledges the job. */
export function useInstallation<Frame>(
  job: CommandJob<Frame>,
  request: ProviderPlaceRequest,
): Installation<Frame> {
  const bridge = usePlatformBridge();
  const [progress, setProgress] = useState<Progress<Frame> & { readonly isStarting?: boolean }>({});
  useEffect(
    () =>
      job.watch(bridge, request, (next) => {
        setProgress((current) => {
          if (!current.isStarting) return next;
          return next.frame && !next.refusal
            ? { ...next, isReplay: false }
            : { isInterrupted: true, refusal: next.refusal };
        });
      }),
    [bridge, request, job],
  );

  async function start(): Promise<DaemonReply<unknown>> {
    setProgress((current) => ({ ...current, isStarting: current.refusal === undefined }));
    const result = await job.start(bridge, request);
    if (result.status === "refused") {
      setProgress((current) => ({ ...current, isStarting: false }));
    }
    return result;
  }
  function clearInterruption(): void {
    setProgress((current) =>
      current.isInterrupted ? { ...current, isInterrupted: false } : current,
    );
  }
  return { ...progress, start, clearInterruption };
}

interface Installation<Frame> extends Progress<Frame> {
  readonly isStarting?: boolean;
  readonly start: () => Promise<DaemonReply<unknown>>;
  readonly clearInterruption: () => void;
}
