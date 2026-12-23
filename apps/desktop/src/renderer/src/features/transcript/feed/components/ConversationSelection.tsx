import { useEffect, useState } from "react";

import { SendToDraft, type SelectionEnd } from "#renderer/components/SendToDraft/SendToDraft.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ViewportSelectionTracker } from "../../viewport/selection/tracker.js";

/** Position the action at the selected text while the viewport owns a selection. */
export function ConversationSelection(props: {
  readonly tracker: ViewportSelectionTracker;
  readonly read: () => Promise<string | undefined>;
  readonly sessionStore: SessionStore;
}): React.JSX.Element | null {
  const { tracker, sessionStore } = props;
  const ownerWindow = useOwnerWindow();
  const [end, setEnd] = useState<SelectionEnd>();
  useEffect(() => {
    const place = (): void => {
      const selection = tracker.selection ? ownerWindow.getSelection() : null;
      if (!selection?.rangeCount || selection.isCollapsed) {
        setEnd(undefined);
        return;
      }
      const range = selection.getRangeAt(0);
      const rects = range.getClientRects();
      const rect = rects[rects.length - 1];
      setEnd(rect ? { x: rect.right, y: rect.bottom } : undefined);
    };
    const release = tracker.subscribe(place);
    ownerWindow.addEventListener("scroll", place, true);
    ownerWindow.addEventListener("resize", place);
    return () => {
      release();
      ownerWindow.removeEventListener("scroll", place, true);
      ownerWindow.removeEventListener("resize", place);
    };
  }, [ownerWindow, tracker]);
  return end === undefined ? null : (
    <SendToDraft
      end={end}
      read={props.read}
      append={(text) => sessionStore.composerRequests.appendToDraft(text)}
    />
  );
}
