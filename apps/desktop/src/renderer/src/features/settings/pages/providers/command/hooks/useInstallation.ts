import { useContext, useEffect, useState } from "react";
import { ReadVisibilityContext } from "#renderer/components/LoadingNotice/context.js";
import type { ProviderPlaceRequest } from "@ai-sidekicks/contracts/provider/settings";
import type { CommandJob, Progress } from "#renderer/services/daemon/installation.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** Reconcile the last outcome on reconnect. A start reply only acknowledges the job. */
export function useInstallation<Frame extends { readonly state: string }>(
  job: CommandJob<Frame>,
  request: ProviderPlaceRequest,
): Installation<Frame> {
  const bridge = usePlatformBridge();
  const visible = useContext(ReadVisibilityContext);
  const [progress, setProgress] = useState<Progress<Frame> & { readonly isStarting?: boolean }>({});
  const follow = visible || progress.isStarting || progress.frame?.state === "running";
  useEffect(() => {
    if (!follow) return;
    return job.watch(bridge, request, (next) => {
      setProgress((current) => {
        if (!current.isStarting) return next;
        return next.frame && !next.refusal
          ? { ...next, isReplay: false }
          : { isInterrupted: true, refusal: next.refusal };
      });
    });
  }, [bridge, request, job, follow]);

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
