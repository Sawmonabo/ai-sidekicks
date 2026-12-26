import { useEffect } from "react";
import type { InlineRefusalProps } from "#renderer/components/Refusal/InlineRefusal.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { Clock } from "#renderer/lib/clock.js";
import { ACCOUNT_LIST_READ_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import { useSharedFeedState } from "#renderer/store/hooks/useSharedFeedState.js";
import { failedRead } from "#renderer/store/providers/lead.js";
import {
  NO_TRIGGERING_EVENT_KINDS,
  requestReadOnWindowFocus,
} from "#renderer/store/reads/triggers.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import {
  createProviderAccountRead,
  type ProviderAccountRead,
  type ProviderAccountState,
} from "../reading.js";

/** Only a visible reader keeps the bridge's registry open. */
export interface ProviderAccountReadHold {
  readonly read: ProviderAccountRead | undefined;
  readonly state: ProviderAccountState;
  readonly failure: InlineRefusalProps | undefined;
}

/** Observe the shared registry, rechecking it on return to this window. */
export function useProviderAccountRead(
  bridge: PlatformBridge,
  clock: Clock,
): ProviderAccountReadHold & { readonly read: ProviderAccountRead };
export function useProviderAccountRead(
  bridge: PlatformBridge,
  clock: Clock,
  enabled: boolean,
): ProviderAccountReadHold;
export function useProviderAccountRead(
  bridge: PlatformBridge,
  clock: Clock,
  enabled = true,
): ProviderAccountReadHold {
  const read = enabled ? createProviderAccountRead(bridge, clock) : undefined;
  const owner = useOwnerWindow();
  useEffect(() => {
    if (read === undefined) return;
    return requestReadOnWindowFocus(
      { triggeringEventKinds: NO_TRIGGERING_EVENT_KINDS, requestRead: read.refresh },
      owner,
    );
  }, [owner, read]);
  const state = useSharedFeedState(read?.feed, UNREAD);
  return { read, state, failure: failedRead({ read, state }, ACCOUNT_LIST_READ_WORDS.refused) };
}

const UNREAD: ProviderAccountState = { kind: "not-loaded" };
