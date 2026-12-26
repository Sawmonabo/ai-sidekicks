import type { Menu } from "@base-ui/react/menu";
import { createContext, useContext, useLayoutEffect, useState, type MouseEvent } from "react";

/** Keep an open menu's anchor in the session window until it dismisses. */
export const SessionMenuAnchor: React.Context<(key: string | undefined) => void> = createContext<
  (key: string | undefined) => void
>(() => undefined);

/** A right-click anchors to the pointer. A keyboard press anchors to the focused button. */
export function useRowMenu(
  key: string,
  isCurrent: () => boolean,
): {
  readonly anchor: Anchor | undefined;
  readonly showTitle: boolean;
  readonly open: (event: MouseEvent<HTMLElement>, showTitle?: boolean) => void;
  readonly dismiss: () => void;
} {
  const [anchor, setAnchor] = useState<Anchor>();
  const [showTitle, setShowTitle] = useState(false);
  const hold = useContext(SessionMenuAnchor);
  const available = isCurrent();
  useLayoutEffect(() => {
    if (!anchor) return;
    if (!available) {
      setAnchor(undefined);
      return;
    }
    hold(key);
    return () => hold(undefined);
  }, [anchor, hold, key, available]);
  return {
    anchor: available ? anchor : undefined,
    showTitle,
    open(event, clipped = false) {
      event.preventDefault();
      if (!isCurrent()) return;
      const { clientX, clientY, currentTarget } = event;
      setShowTitle(clipped);
      setAnchor(
        event.button === 2
          ? { getBoundingClientRect: () => DOMRect.fromRect({ x: clientX, y: clientY }) }
          : currentTarget,
      );
    },
    dismiss: () => setAnchor(undefined),
  };
}

type Anchor = NonNullable<Menu.Positioner.Props["anchor"]>;
