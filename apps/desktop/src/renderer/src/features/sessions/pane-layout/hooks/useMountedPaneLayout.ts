import { useEffect } from "react";

import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";

import type { PaneLayoutActs } from "../acts.js";
import { mountedPaneLayouts, type MountedPaneLayouts } from "../mounted.js";

/** Register this pane layout's acts as its window's while it is mounted. */
export function useMountedPaneLayout(
  acts: PaneLayoutActs,
  mountedLayouts: MountedPaneLayouts = mountedPaneLayouts,
): void {
  const ownerDocument = useOwnerWindow().document;
  const { isFocused } = useSessionViews();
  useEffect(
    () => (isFocused ? mountedLayouts.adopt(acts, ownerDocument) : undefined),
    [isFocused, acts, mountedLayouts, ownerDocument],
  );
}
