import { useMemo } from "react";

import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { buildBridgeCommands } from "../contributions/commands.js";

/** Keep the registered command identities stable for as long as the window owns this bridge. */
export function useBridgeCommands(): readonly CommandDefinition[] {
  const bridge = usePlatformBridge();
  return useMemo(() => buildBridgeCommands(bridge), [bridge]);
}
