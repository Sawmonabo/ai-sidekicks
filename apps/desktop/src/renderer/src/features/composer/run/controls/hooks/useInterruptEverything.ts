import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useCallback, useEffect, useSyncExternalStore } from "react";
import type { SessionInterruptOutcome } from "@ai-sidekicks/contracts/run/children";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/selection.js";
import { formatChordForPlatform } from "#renderer/lib/chord/format.js";
import { useKeybindingSnapshot } from "#renderer/registries/keybindings/hooks/useKeybindingSnapshot.js";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import { stopAllChildRuns } from "#renderer/services/daemon/child-run-stop.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { stopsFor } from "#renderer/store/session/stops.js";
import {
  interruptEverything,
  INTERRUPT_EVERYTHING_COMMAND_ID,
} from "#renderer/features/composer/contributions/commands.js";

/** Publish the same stop to the window and the working line while any part of the tree is live. */
export function useInterruptEverything(
  bridge: PlatformBridge,
  session: SessionStore,
  active: boolean,
): {
  readonly stop: () => Promise<void>;
  readonly busy: boolean;
  readonly title: string;
  readonly failures: readonly SessionInterruptOutcome[];
} {
  const stops = stopsFor(session);
  const { busy, response } = useSyncExternalStore(stops.subscribe, stops.snapshot);
  const { bindings } = useKeybindingSnapshot(keybindingOverrides);
  const chord = bindings.find(
    (binding) => binding.commandId === INTERRUPT_EVERYTHING_COMMAND_ID,
  )?.chord;
  const title =
    "Interrupt everything" +
    (chord === undefined ? "" : " · " + formatChordForPlatform(chord, HOST_KEYBOARD_CONVENTION));
  const stop = useCallback(
    () =>
      stops.stop(() =>
        stopAllChildRuns(bridge, {
          sessionId: heldIdAsWireId<SessionId>(session.sessionId),
          interruptEverything: true,
        }),
      ),
    [bridge, session, stops],
  );
  const { isCommandTarget } = useSessionViews();
  useEffect(
    () => (active && isCommandTarget ? interruptEverything.publish(stop) : undefined),
    [active, isCommandTarget, stop],
  );
  return {
    stop,
    busy,
    title,
    failures: response?.sessions.filter((outcome) => outcome.failure !== undefined) ?? [],
  };
}
