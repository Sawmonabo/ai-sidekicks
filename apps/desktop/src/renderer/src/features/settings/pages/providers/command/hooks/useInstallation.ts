import { useEffect, useState } from "react";
import type { DaemonWirePayload, DaemonWireRequest } from "#shared/preload-api.js";

import { PROVIDER_INSTALL_STREAM, PROVIDER_UPDATE_STREAM } from "#shared/daemon/streams.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";

/** Reconcile the last outcome on reconnect. A start reply only acknowledges the job. */
export function useInstallation<
  Stream extends typeof PROVIDER_INSTALL_STREAM | typeof PROVIDER_UPDATE_STREAM,
>(stream: Stream, request: DaemonWireRequest<Stream>): Installation<DaemonWirePayload<Stream>> {
  type Frame = DaemonWirePayload<Stream>;
  const bridge = usePlatformBridge();
  const [progress, setProgress] = useState<Progress<Frame>>({});
  useEffect(() => {
    let first = true;
    // A restarted service sends no frame for a job it no longer knows about.
    function interrupt(current: Progress<Frame>): Progress<Frame> {
      return current.isStarting || current.frame?.state === "running"
        ? { isInterrupted: true, refusal: current.refusal }
        : current;
    }
    return openReopeningSubscription<Frame>({
      signal: bridge.transportReconnect,
      subject: stream,
      firstOpenFailure: "refuseAndRetry",
      open: (deliver, onEnded) => {
        first = true;
        return bridge.daemon.subscribe(stream, request, deliver, onEnded);
      },
      onFrame: (frame) => {
        const replay = first;
        first = false;
        setProgress((current) => ({ frame, isReplay: replay && !current.isStarting }));
      },
      onReopened: () => {
        // A different command may have replaced this installation during the gap.
        // Keep interrupted jobs visible and let a replay supply any settled update.
        if (first) {
          setProgress((current) => {
            const next = interrupt(current);
            return stream === PROVIDER_UPDATE_STREAM && next.frame ? {} : next;
          });
        }
      },
      onReopenRefusal: (refusal) =>
        setProgress((current) => ({ ...(refusal ? interrupt(current) : current), refusal })),
    });
  }, [bridge, request, stream]);

  async function start(): Promise<DaemonReply<unknown>> {
    setProgress((current) => ({ ...current, isStarting: current.refusal === undefined }));
    const result = await callDaemon(
      bridge,
      stream === PROVIDER_INSTALL_STREAM
        ? "provider.install.start"
        : "provider.installUpdate.start",
      request,
    );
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

interface Progress<Frame> {
  readonly frame?: Frame;
  readonly isStarting?: boolean;
  readonly isInterrupted?: boolean;
  readonly isReplay?: boolean;
  readonly refusal?: Refusal | undefined;
}

interface Installation<Frame> extends Progress<Frame> {
  readonly start: () => Promise<DaemonReply<unknown>>;
  readonly clearInterruption: () => void;
}
