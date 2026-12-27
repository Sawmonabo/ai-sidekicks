// The React binding for this window's machine-settings store.

import { useCallback, useEffect, useSyncExternalStore } from "react";

import type { MachineSettings } from "@ai-sidekicks/contracts/machine/settings";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { type KeyBoundValueAccess, useKeyBoundValue } from "#renderer/hooks/useKeyBoundValue.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { requestReadOnWindowFocus } from "#renderer/store/reads/triggers.js";
import type { MachineSettingsStore } from "../store.js";
import {
  NOTHING_CHOSEN,
  effectiveSettings,
  type MachineSettingsChanges,
  type MachineSettingsMember,
  type MachineSettingsWriteRefusal,
  type MachineSettingsSnapshot,
} from "../snapshot.js";
import { machineSettingsHolder } from "../holder.js";

/** What a page reads and what it presses, as one object so a row takes one prop set. */
export interface MachineSettingsBinding {
  readonly snapshot: MachineSettingsSnapshot;
  /** The effective settings: what the service answered, or the defaults. */
  readonly settings: MachineSettings;
  readonly isPending: (member: MachineSettingsMember) => boolean;
  /** The refusal the member's last write was answered with, or `undefined` where none was. */
  readonly refusalFor: (member: MachineSettingsMember) => MachineSettingsWriteRefusal | undefined;
  readonly choose: <Member extends MachineSettingsMember>(
    member: Member,
    value: MachineSettingsChanges[Member],
  ) => void;
  /** Sends a member's refused change again, as its `Try again` asks. */
  readonly retry: (member: MachineSettingsMember) => void;
  /** Opens the feed again, as a failed read's `Try again` asks. */
  readonly readAgain: () => void;
}

/**
 * Bind this window's machine settings over the bridge's `machineSettings`.
 *
 * The store is acquired in an effect and only read during render, because acquiring can
 * dispose the store a replaced bridge left behind. The effect has no teardown: the store
 * lives as long as its bridge. A page that renders before the effect settles gets the
 * unanswered snapshot, never a disposed store.
 */
export function useMachineSettings(bridge: PlatformBridge): MachineSettingsBinding {
  // Held against the transport, so a second page in the window opens on the store the first
  // acquired, and a page carried across a scenario switch never reads the retired bridge's store.
  const { value: store, subscribe } = useMachineSettingsStore(bridge, true);
  const read = useCallback(() => store?.snapshot() ?? NOTHING_CHOSEN, [store]);
  const snapshot = useSyncExternalStore(subscribe, read, read);
  // The window's return re-opens a refused feed; the transport's return is the feed's own.
  const ownerWindow = useOwnerWindow();
  useEffect(
    () => (store === undefined ? undefined : requestReadOnWindowFocus(store, ownerWindow)),
    [store, ownerWindow],
  );
  return {
    snapshot,
    settings: effectiveSettings(snapshot),
    isPending: (member) => snapshot.pendingMembers.has(member),
    refusalFor: (member) => snapshot.refusalByMember.get(member),
    choose: (member, value) => {
      // Acquire rather than read: a press must move a store, and an event handler runs after
      // the passive effect that acquired it. The write never rejects: a refusal lands in the
      // snapshot.
      void machineSettingsHolder.acquireIfLive(bridge)?.choose(member, value, ownerWindow);
    },
    retry: (member) => {
      void machineSettingsHolder.acquireIfLive(bridge)?.retry(member, ownerWindow);
    },
    readAgain: () => {
      machineSettingsHolder.acquireIfLive(bridge)?.readAgain();
    },
  };
}

/** Share the settings feed from the service's first answer, including before a page opens. */
export function useMachineSettingsStore(
  bridge: PlatformBridge,
  hasServiceAnswered: boolean,
): KeyBoundValueAccess<MachineSettingsStore> {
  const start = useCallback(
    (store: MachineSettingsStore) => {
      if (hasServiceAnswered) store.start();
    },
    [hasServiceAnswered],
  );
  return useKeyBoundValue(machineSettingsHolder, bridge, start);
}
