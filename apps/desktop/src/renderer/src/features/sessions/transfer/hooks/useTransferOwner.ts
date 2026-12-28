import { useCallback, useSyncExternalStore } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { machineName } from "#renderer/services/platform/hooks/useMachineName.js";

/** The transfer surface already follows the signed names. Resolve only the visible Open action. */
export function useTransferOwner(
  bridge: PlatformBridge,
  destination: SessionId | undefined,
): string | undefined {
  const owners = bridge.machines?.sessionOwners;
  const watch = useCallback(
    (notify: () => void) =>
      owners && destination ? owners.watch(destination, notify) : () => undefined,
    [owners, destination],
  );
  const id = useSyncExternalStore(watch, () => destination && owners?.snapshot(destination));
  const account = bridge.web?.account ?? bridge.desktop?.directory;
  return account && id ? machineName({ account }, id, "") : undefined;
}
