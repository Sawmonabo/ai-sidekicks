// Drives one composer's provider-command enumeration from the command list, and reads it back.

import { useEffect, useSyncExternalStore } from "react";

import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { ComposerTarget } from "../../target.js";
import type { ProviderCommandEnumeration } from "../provider/enumeration.js";
import type { ProviderCommandReadState } from "#renderer/services/daemon/session/provider-commands.js";

/**
 * Drive one composer's enumeration from the command list that opens it, and read it back. Opening
 * is the command list's decision, since the leading slash makes the reading live; other readers
 * observe the same holder without opening it, so the composer never asks twice.
 */
export function useProviderCommandEnumeration(options: {
  readonly enumeration: ProviderCommandEnumeration;
  readonly bridge: PlatformBridge;
  readonly target: ComposerTarget | undefined;
  readonly isOpen: boolean;
}): ProviderCommandReadState {
  const { enumeration, bridge, target, isOpen } = options;
  const sessionId = target?.sessionId;
  const providerName = target?.providerName;
  useEffect(() => {
    if (!isOpen || sessionId === undefined) {
      enumeration.close();
      return;
    }
    enumeration.open({ bridge, sessionId, providerName });
    return () => enumeration.close();
  }, [enumeration, bridge, sessionId, providerName, isOpen]);

  return useSyncExternalStore(enumeration.subscribe, enumeration.snapshot, enumeration.snapshot);
}
