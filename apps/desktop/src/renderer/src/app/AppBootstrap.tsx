// The bridge gate. With a bridge the app opens its windows; without one, it opens one window to say
// so, since the console document it runs in is never shown.

import { useState } from "react";
import { createPortal } from "react-dom";

import { useBridgeResolution } from "#renderer/services/platform/hooks/useBridgeResolution.js";
import {
  BridgeContext,
  type BridgeResolution,
  type BridgeUnavailable,
} from "#renderer/services/platform/bridge-context.js";
import type { OpenWindows } from "#renderer/services/window/open-windows.js";
import { sessionReadThroughDaemon } from "#renderer/services/daemon/session/read/base-state.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { useBridgeUnavailableWindow } from "./hooks/useBridgeUnavailableWindow.js";
import { DesktopSelection } from "./window/machines.js";
import { AppWindows } from "./AppWindows.js";
import { windowMountPoint } from "./window/document.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";

/** What the provider stack hands the gate. */
export interface AppBootstrapProps {
  /** The windows the console document opens. */
  readonly openWindows: OpenWindows;
}

/**
 * Open the app's windows once the bridge resolves, or one window saying it cannot.
 *
 * The failure card is a component boundary rather than a later `if`: everything below holds a
 * resolved bridge, and the hooks that need it throw without one and cannot be called
 * conditionally. A desktop selection replaces view state while keeping native windows open.
 */
export function AppBootstrap(props: AppBootstrapProps): React.JSX.Element {
  const resolution = useBridgeResolution();
  if (resolution.status === "unavailable") {
    return (
      <BridgeUnavailableWindow
        openWindows={props.openWindows}
        unavailable={resolution.unavailable}
      />
    );
  }
  if (resolution.bridge.desktop)
    return (
      <DesktopWindows
        openWindows={props.openWindows}
        resolution={resolution}
        desktop={resolution.bridge.desktop}
      />
    );
  return (
    <AppWindows
      bridge={resolution.bridge}
      readSession={sessionReadThroughDaemon(resolution.bridge)}
      openWindows={props.openWindows}
    />
  );
}

/** The desktop always starts here. Only the stores below this boundary belong to a selection. */
function DesktopWindows({
  openWindows,
  resolution,
  desktop,
}: AppBootstrapProps & {
  readonly resolution: Extract<BridgeResolution, { status: "ready" }>;
  readonly desktop: NonNullable<
    Extract<BridgeResolution, { status: "ready" }>["bridge"]["desktop"]
  >;
}): React.JSX.Element {
  const [selection, change] = useState<DesktopSelection>(
    () => new DesktopSelection(desktop, (next) => change(next)),
  );
  const { bridge } = selection;
  return (
    <BridgeContext value={{ ...resolution, bridge }}>
      <AppWindows
        key={selection.generation}
        selection={selection}
        bridge={bridge}
        readSession={sessionReadThroughDaemon(bridge)}
        openWindows={openWindows}
      />
    </BridgeContext>
  );
}

/** The one window saying no bridge resolved, holding the card. */
function BridgeUnavailableWindow(props: {
  readonly openWindows: OpenWindows;
  readonly unavailable: BridgeUnavailable;
}): React.JSX.Element | null {
  const opened = useBridgeUnavailableWindow(props.openWindows);
  if (opened === undefined) {
    return null;
  }
  return createPortal(
    // This window has no frame to mount the announcer, so it mounts its own for the card.
    <LiveAnnouncerProvider>
      <div className="meridian-frame meridian-frame--bare">
        <Nothing
          kind="error"
          title="This window cannot reach the app"
          detail={props.unavailable.detail}
        />
      </div>
    </LiveAnnouncerProvider>,
    windowMountPoint(opened.window.document),
  );
}
