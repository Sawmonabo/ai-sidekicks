import type {
  MachineFolderListRequest,
  MachineFolderListResponse,
} from "@ai-sidekicks/contracts/repo/folders";
import { useCallback, useEffect, useMemo, useState } from "react";
import { REFRESH_DEBOUNCE_MS } from "#renderer/lib/reads/refresh/caps.js";
import { useBridgeClock } from "../../platform/hooks/useClock.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { callDaemon, type DaemonReply } from "../reply.js";
import { useDaemonRead } from "./useDaemonRead.js";

/** Keep the current path while a machine with a partial listing looks up matching folders. */
export function useMachineFolders(
  bridge: PlatformBridge,
  location: MachineFolderListRequest,
  hidden: boolean,
  filter: string,
): {
  readonly localFilter: string;
  readonly shown: MachineFolderListResponse | undefined;
  readonly reply: DaemonReply<MachineFolderListResponse> | undefined;
  readonly retry: (() => void) | undefined;
} {
  const clock = useBridgeClock();
  const listing = useDaemonRead(
    useCallback(
      (signal: AbortSignal) =>
        callDaemon(
          bridge,
          "machine.folder.list",
          location.top ? location : { ...location, showHidden: hidden },
          { signal },
        ),
      [bridge, location, hidden],
    ),
  );
  const shown = listing.reply?.status === "served" ? listing.reply.value : undefined;
  const folder = shown && !shown.top ? shown : undefined;
  const distro = typeof folder?.place === "object" ? folder.place : undefined;
  const query = folder?.more ? filter : "";
  const [pending, setPending] = useState("");
  useEffect(() => {
    if (!query || query === pending) return;
    const timeout = clock.scheduleTimeout(() => setPending(query), REFRESH_DEBOUNCE_MS);
    return () => clock.cancel(timeout);
  }, [clock, query, pending]);
  // A complete page is filtered locally. Only the machine can find matches past the page limit.
  const search = useMemo(
    () =>
      !folder || !query || query !== pending
        ? undefined
        : (signal: AbortSignal) =>
            callDaemon(
              bridge,
              "machine.folder.list",
              {
                path: folder.path,
                ...(distro ? { place: distro } : {}),
                showHidden: hidden,
                filter: pending,
              },
              { signal },
            ),
    [bridge, distro, folder, hidden, pending, query],
  );
  const narrowed = useDaemonRead(search);
  const { reply, retry } = query ? narrowed : listing;
  return { shown, reply, retry, localFilter: query ? "" : filter };
}
