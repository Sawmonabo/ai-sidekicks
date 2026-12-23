import type { Menu } from "@base-ui/react/menu";
import { useState, type MouseEvent } from "react";

/** A right-click anchors to the pointer. A keyboard press anchors to the focused button. */
export function useRowMenu(): {
  readonly anchor: Anchor | undefined;
  readonly open: (event: MouseEvent<HTMLElement>) => void;
  readonly dismiss: () => void;
} {
  const [anchor, setAnchor] = useState<Anchor>();
  return {
    anchor,
    open(event) {
      event.preventDefault();
      const { clientX, clientY, currentTarget } = event;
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
