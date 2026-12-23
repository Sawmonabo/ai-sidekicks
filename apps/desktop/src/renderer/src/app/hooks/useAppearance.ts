// The app's appearance: the record main paints, the one copy there is, applied to every open
// window's document root as each one arrives, to each window opened after it before it draws, and
// to the console document's own root, so a size measured there is the one the windows draw at.
// Main puts a picked scheme in force at the press, so every window turns at once; a scheme whose
// save failed stays in force, and Settings › Appearance alone says so. The client is held per
// bridge and closed with it, as the UI-state store is.

import { useLayoutEffect } from "react";

import { useSubjectScopedResource } from "#renderer/hooks/subject-scoped/useSubjectScopedResource.js";
import { type SubjectScopedDisposal } from "#renderer/lib/subject-scoped/disposal.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { AppearanceClient } from "#renderer/services/window/appearance-client.js";
import type { OpenWindows } from "#renderer/services/window/open-windows.js";
import type { AppearanceRecord, PaintedAppearance } from "#shared/appearance.js";
import { DARK_SCHEME_QUERY } from "#renderer/lib/appearance.js";
import { applyAppearance } from "../token-installation.js";

/** The record main paints kept on every document root the app draws; the client for the acts. */
export function useAppearance(bridge: PlatformBridge, openWindows: OpenWindows): AppearanceClient {
  const { value: client } = useSubjectScopedResource<AppearanceClient>(
    bridge,
    undefined,
    () => new AppearanceClient(bridge.window),
    APPEARANCE_CLIENT_DISPOSAL,
  );

  // Before paint, so a record that arrives with the first frame is not drawn a frame late. The
  // record is applied again when the platform's scheme changes, which main sends no record for,
  // so the root's resolved scheme follows it under `system`.
  useLayoutEffect(() => {
    let stopApplying: () => void = () => undefined;
    let latest: AppearanceRecord | undefined;
    const applyLatest = (): void => {
      const record = latest;
      if (record === undefined) {
        return;
      }
      stopApplying();
      applyAppearance(document, record);
      stopApplying = openWindows.prepareEveryDocument((windowDocument) => {
        applyAppearance(windowDocument, record);
      });
    };
    const stopHearing = client.subscribe((painted: PaintedAppearance) => {
      latest = painted.record;
      applyLatest();
    });
    const platformScheme = window.matchMedia(DARK_SCHEME_QUERY);
    platformScheme.addEventListener("change", applyLatest);
    return () => {
      stopHearing();
      platformScheme.removeEventListener("change", applyLatest);
      stopApplying();
    };
  }, [client, openWindows]);

  return client;
}

/** A client is closed with its bridge, and a closed one is replaced rather than reused. */
const APPEARANCE_CLIENT_DISPOSAL: SubjectScopedDisposal<AppearanceClient> = {
  dispose: (client) => {
    client.close();
  },
  isClosed: (client) => client.isClosed,
};
