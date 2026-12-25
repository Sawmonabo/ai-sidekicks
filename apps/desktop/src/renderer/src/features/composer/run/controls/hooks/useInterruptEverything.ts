import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useCallback, useLayoutEffect, useSyncExternalStore } from "react";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import type { SessionInterruptOutcome } from "@ai-sidekicks/contracts/run/children";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { formatChordForPlatform } from "#renderer/lib/chord/format.js";
import { useKeybindingSnapshot } from "#renderer/registries/keybindings/hooks/useKeybindingSnapshot.js";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import { stopAllChildRuns } from "#renderer/services/daemon/child-run-stop.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { stopsFor } from "#renderer/store/session/stops.js";
import {
  publishInterruptEverything,
  INTERRUPT_EVERYTHING_COMMAND_ID,
} from "#renderer/features/composer/contributions/commands.js";

/** Publish the same stop to the window and the working line while any part of the tree is live. */
export function useInterruptEverything(
  bridge: PlatformBridge,
  session: SessionStore,
  active: boolean,
  turn: string | undefined,
): {
  readonly stop: () => Promise<void>;
  readonly busy: boolean;
  readonly title: string | undefined;
  readonly failures: readonly SessionInterruptOutcome[];
  readonly summary: string | undefined;
  readonly dismiss: () => void;
} {
  const stops = stopsFor(session);
  const announce = useAnnounce();
  const {
    busy,
    response,
    summary,
    turn: stopped,
  } = useSyncExternalStore(stops.subscribe, stops.snapshot);
  const owner = useOwnerWindow().document;
  const id = structuralKey([session.sessionId, turn ?? ""]);
  const current = stopped !== undefined && (turn === undefined || id === stopped);
  const { bindings } = useKeybindingSnapshot(keybindingOverrides);
  const chord = bindings.find(
    (binding) => binding.commandId === INTERRUPT_EVERYTHING_COMMAND_ID,
  )?.chord;
  const title =
    chord === undefined ? undefined : formatChordForPlatform(chord, HOST_KEYBOARD_CONVENTION);
  const stop = useCallback(
    () =>
      stops.stop(
        () =>
          stopAllChildRuns(bridge, {
            sessionId: heldIdAsWireId<SessionId>(session.sessionId),
            interruptEverything: true,
            confirmedRuns: [],
          }),
        announce,
        id,
      ),
    [bridge, session, stops, announce, id],
  );
  const { isCommandTarget } = useSessionViews();
  useLayoutEffect(
    () => (active && isCommandTarget ? publishInterruptEverything(owner, { id, stop }) : undefined),
    [active, isCommandTarget, owner, id, stop],
  );
  useLayoutEffect(() => {
    if (stopped !== undefined && !current && stops.snapshot().response === response) {
      stops.dismiss();
    }
  }, [current, stopped, stops, response]);
  return {
    stop,
    busy,
    title,
    failures: current
      ? (response?.sessions.filter((outcome) => outcome.failure !== undefined) ?? [])
      : [],
    summary: current ? summary : undefined,
    dismiss: stops.dismiss,
  };
}
