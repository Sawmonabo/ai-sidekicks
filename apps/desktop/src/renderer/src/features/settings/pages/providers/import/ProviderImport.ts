import { useMemo, type ReactNode } from "react";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderImportProgress } from "@ai-sidekicks/contracts/provider/import";
import { SESSION_IMPORT_STREAM } from "#shared/daemon/streams.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import { useProviderImport, type ProviderImportCalls } from "./hooks/useProviderImport.js";
import { providerImportPanelMount } from "./panel/mount.js";

/** Hold one subscription for this provider while the settings page is open. */
export function ProviderImport(props: { readonly provider: ProviderId }): ReactNode {
  const bridge = usePlatformBridge();
  const calls = useMemo<ProviderImportCalls>(
    () => ({
      preview: async (request) =>
        unwrapDaemonReply(await callDaemon(bridge, "session.import.preview", request)),
      begin: async (request) =>
        unwrapDaemonReply(await callDaemon(bridge, "session.import.start", request)),
      stop: async (request) => {
        unwrapDaemonReply(await callDaemon(bridge, "session.import.stop", request));
      },
      subscribe: (request, onFrame, onReopenRefusal) =>
        openReopeningSubscription<ProviderImportProgress>({
          signal: bridge.transportReconnect,
          subject: SESSION_IMPORT_STREAM,
          firstOpenFailure: "refuseAndRetry",
          open: (deliver, onEnded) =>
            bridge.daemon.subscribe(SESSION_IMPORT_STREAM, request, deliver, onEnded),
          onFrame,
          onReopenRefusal,
        }),
    }),
    [bridge],
  );
  const model = useProviderImport(props.provider, calls);
  return providerImportPanelMount.render({ model });
}
