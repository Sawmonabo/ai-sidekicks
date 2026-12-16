import { useEffect, useState } from "react";
import type { DaemonWireRequest, DaemonWirePayload } from "#shared/preload-api.js";

import { PROVIDER_INSTALL_STREAM, PROVIDER_UPDATE_STREAM } from "#shared/daemon/streams.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";

/** Keep the last installer or updater outcome while a progress stream reconnects. */
export function useInstallation<
  Stream extends typeof PROVIDER_INSTALL_STREAM | typeof PROVIDER_UPDATE_STREAM,
>(stream: Stream, request: DaemonWireRequest<Stream>): Progress<DaemonWirePayload<Stream>> {
  type Frame = DaemonWirePayload<Stream>;
  const bridge = usePlatformBridge();
  const [progress, setProgress] = useState<Progress<Frame>>({});
  useEffect(
    () =>
      openReopeningSubscription<Frame>({
        signal: bridge.transportReconnect,
        subject: stream,
        firstOpenFailure: "refuseAndRetry",
        open: (deliver, onEnded) => bridge.daemon.subscribe(stream, request, deliver, onEnded),
        onFrame: (frame) => setProgress({ frame }),
        onReopenRefusal: (refusal) =>
          setProgress((current) =>
            refusal === undefined
              ? current.frame === undefined
                ? {}
                : { frame: current.frame }
              : { ...current, refusal },
          ),
      }),
    [bridge, request, stream],
  );
  return progress;
}

interface Progress<Frame> {
  readonly frame?: Frame;
  readonly refusal?: Refusal;
}
