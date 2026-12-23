import { useState } from "react";

import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { PaneLayoutStore } from "../store.js";

/**
 * Holds one layout store for the lifetime of the component that owns it.
 *
 * Construction stays out of the render body, where React may discard the result and leave
 * subscribers on a store nothing mutates.
 */
export function usePaneLayoutStore(): PaneLayoutStore {
  const paneWindows = useLatestRef(useSessionViews().paneWindows);
  const [layout] = useState(
    () => new PaneLayoutStore((address) => paneWindows.current?.raise(address) ?? false),
  );
  return layout;
}
