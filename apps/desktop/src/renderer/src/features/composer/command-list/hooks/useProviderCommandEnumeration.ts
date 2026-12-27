// Drives one composer's provider-command enumeration from the command list, and reads it back.

import { useContext, useLayoutEffect, useSyncExternalStore } from "react";

import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { ComposerTarget } from "../../target.js";
import type { ProviderCommandEnumeration } from "../provider/enumeration.js";
import type { ProviderCommandReadState } from "#renderer/services/daemon/session/provider-commands.js";
import { watchSessionWorkspace } from "#renderer/services/daemon/session/workspace.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { ComposerLeadContext } from "../../chips/hooks/useComposerLead.js";

/**
 * Drive one composer's enumeration from the command list that opens it, and read it back. Opening
 * is the command list's decision, since the leading slash makes the reading live; other readers
 * observe the same holder without opening it, so the composer never asks twice.
 */
export function useProviderCommandEnumeration(options: {
  readonly enumeration: ProviderCommandEnumeration;
  readonly bridge: PlatformBridge;
  readonly target: ComposerTarget | undefined;
  readonly sessionStore?: SessionStore | undefined;
  readonly isOpen: boolean;
}): ProviderCommandReadState {
  const { enumeration, bridge, target, sessionStore, isOpen } = options;
  const sessionId = target?.sessionId;
  const providerName = target?.providerName;
  const providerAccountId =
    useContext(ComposerLeadContext)?.lead?.binding.providerAccountId ?? undefined;
  useLayoutEffect(() => {
    if (!isOpen || sessionId === undefined) {
      enumeration.close();
      return;
    }
    const open = () => enumeration.open({ bridge, sessionId, providerName, providerAccountId });
    const refresh = () => {
      enumeration.close();
      open();
    };
    open();
    const stopWorkspace = sessionStore && watchSessionWorkspace(sessionStore, refresh);
    const stopBinding =
      sessionStore &&
      subscribeToSessionEventKinds(
        sessionStore,
        ["agent.providerBinding.changed", "agent.providerBinding.changeFailed"],
        refresh,
      );
    return () => {
      stopBinding?.();
      stopWorkspace?.();
      enumeration.close();
    };
  }, [enumeration, bridge, sessionId, providerName, providerAccountId, isOpen, sessionStore]);

  return useSyncExternalStore(enumeration.subscribe, enumeration.snapshot, enumeration.snapshot);
}
