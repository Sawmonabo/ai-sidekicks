import { useLayoutEffect } from "react";

import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";

import type { SessionPaneControls } from "../../header/panes.js";
import type { PaneLayoutActs } from "../acts.js";
import { mountedPaneLayouts, type InspectorTarget, type MountedPaneLayouts } from "../mounted.js";

/** Register this pane layout's acts as its window's while it is mounted. */
export function useMountedPaneLayout(
  acts: PaneLayoutActs,
  controls: SessionPaneControls | undefined,
  inspector: InspectorTarget | undefined,
  mountedLayouts: MountedPaneLayouts = mountedPaneLayouts,
): void {
  const ownerDocument = useOwnerWindow().document;
  const { isFocused } = useSessionViews();
  useLayoutEffect(
    () => (isFocused ? mountedLayouts.adopt(acts, ownerDocument, controls, inspector) : undefined),
    [isFocused, acts, mountedLayouts, ownerDocument, controls, inspector],
  );
}
