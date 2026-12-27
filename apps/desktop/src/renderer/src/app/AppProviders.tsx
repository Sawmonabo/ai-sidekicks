// The provider stack the console document mounts, and the composition that runs before any
// window renders.
//
// Composition runs at module scope so "a window exists" and "its features are composed" are one
// fact: a screen resolves the registry during render, and an effect would run after first paint.
// The registries are named here so a test or another window composes into registries of its own.
// The tripwire route is armed first because a registrar can report during composition (a second
// owner on one name, a colliding projector claim), and the console document's unhandled errors are
// recorded from then on, before any bridge resolves.

import { useInsertionEffect } from "react";
import { PlatformBridgeProvider } from "#renderer/services/platform/PlatformBridgeProvider.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { BridgeComposition } from "#renderer/services/platform/bridge-context.js";
import { RealClock } from "#renderer/lib/clock.js";
import { windowDiagnosticCapture } from "#renderer/lib/diagnostic-capture/capture.js";
import { routeWindowTripwiresToDiagnosticCapture } from "#renderer/lib/diagnostic-capture/tripwire-route.js";
import { ForwardingClock } from "#renderer/lib/forwarding-clock.js";
import type { OpenWindowFrames } from "#renderer/lib/open-window-frames.js";
import { type WindowOpener } from "#renderer/services/window/open-windows.js";
import { commandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import { entityProjectorRegistry } from "#renderer/registries/entity-projectors/registry.js";
import { inlineCardRegistry } from "#renderer/registries/inline-cards/registry.js";
import { paneRegistry } from "#renderer/registries/panes/registry.js";
import { screenRegistry } from "#renderer/registries/screens/registry.js";
import { useOpenWindows } from "./hooks/useOpenWindows.js";
import { AppBootstrap } from "./AppBootstrap.js";
import { registerFeatureContributions } from "./registrations.js";
import { installMeridianTokens } from "./token-installation.js";

/**
 * The clock the tripwire route stamps its records off.
 *
 * The route is armed before any bridge resolves and the provider rebinds this clock to the
 * window's, so under a fixture a tripwire record carries the scenario's frozen time. Wall time
 * is not restored on unmount: a breach during teardown belongs to that window's transcript.
 */
const tripwireRouteClock = new ForwardingClock(new RealClock());

// The route lives as long as the renderer process, so its detach is dropped.
routeWindowTripwiresToDiagnosticCapture(tripwireRouteClock);

windowDiagnosticCapture.listenTo(window, "consoleDocument");

registerFeatureContributions({
  commands: commandContributionRegistry,
  projectors: entityProjectorRegistry,
  screens: screenRegistry,
  panes: paneRegistry,
  inlineCards: inlineCardRegistry,
});

/** What the root hands the provider stack. */
export interface AppProvidersProps {
  /** How to build the bridge. Absent, the console document reads the preload. */
  readonly composition?: BridgeComposition;
  readonly bridge?: PlatformBridge;
  /** How the console document opens a window a person sees. */
  readonly openWindow: WindowOpener;
  readonly frames: OpenWindowFrames;
}

/**
 * The provider stack: the platform bridge, then the windows. The real clock's frames are paced by
 * the open windows, since the console document the stack mounts in never paints.
 */
export function AppProviders(props: AppProvidersProps): React.JSX.Element {
  const { openWindow, frames } = props;
  const openWindows = useOpenWindows(openWindow, frames);
  // The hidden console measures the first window's floor in a layout effect.
  useInsertionEffect(() => {
    installMeridianTokens(document);
  }, []);
  return (
    <PlatformBridgeProvider
      {...(props.bridge && { bridge: props.bridge })}
      {...(props.composition === undefined ? {} : { composition: props.composition })}
      frames={frames}
      clockToRebind={tripwireRouteClock}
    >
      <AppBootstrap openWindows={openWindows} />
    </PlatformBridgeProvider>
  );
}
