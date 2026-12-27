// Which window a tree is drawn in. Every window a person sees renders from one document's tree
// through a portal, so the global `window` and `document` are the hidden document's, never the
// one a component is in; everything under this provider reads its own through `useOwnerWindow`.

import { type ReactNode, useState } from "react";
import { BrowserBackContext, BrowserBackSteps } from "#renderer/hooks/useBrowserBack.js";

import { useCoarsePointer } from "#renderer/hooks/useCoarsePointer.js";
import { useWindowInsets } from "./useWindowInsets.js";
import { OwnerWindowContext, CoarsePointerContext, WindowInsetsContext } from "./context.js";

/** The window a tree is drawn in, and the tree. */
export interface OwnerWindowProviderProps {
  readonly window: Window;
  readonly children: ReactNode;
}

/** Names the window the tree below is drawn in. */
export function OwnerWindowProvider(props: OwnerWindowProviderProps): React.JSX.Element {
  const [back] = useState(() => new BrowserBackSteps());
  const coarse = useCoarsePointer(props.window);
  const insets = useWindowInsets(props.window);
  return (
    <OwnerWindowContext.Provider value={props.window}>
      <CoarsePointerContext.Provider value={coarse}>
        <WindowInsetsContext.Provider value={insets}>
          <BrowserBackContext value={back}>{props.children}</BrowserBackContext>
        </WindowInsetsContext.Provider>
      </CoarsePointerContext.Provider>
    </OwnerWindowContext.Provider>
  );
}
