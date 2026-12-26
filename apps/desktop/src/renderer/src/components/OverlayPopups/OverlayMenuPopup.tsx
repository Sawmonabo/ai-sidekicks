// A menu's portal, positioner and popup, registered in the window's airspace. `Menu.Root`, the
// trigger, the items and the offset stay with the caller; a menu opened with no trigger, as a
// right-click's is, names its anchor.

import { Menu } from "@base-ui/react/menu";
import { useContext } from "react";

import { useAirspaceRegistration } from "#renderer/hooks/useAirspaceRegistration.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { OverlayFinalFocusContext } from "./final-focus.js";
import { useCollisionPadding } from "./useCollisionPadding.js";
import { overlayClassName } from "./overlay-class-name.js";

/** Props for `OverlayMenuPopup`. */
export interface OverlayMenuPopupProps {
  /** Where the popup portals. The frame's overlay root; `undefined` is its own window's body. */
  readonly container?: HTMLElement | null | undefined;
  /** Preferred side of the anchor, subject to the room in the window. */
  readonly side?: Menu.Positioner.Props["side"];
  /** Distance from the anchor, in pixels, as the positioner takes it. */
  readonly sideOffset?: number | undefined;
  /** What the popup is placed against; absent, the menu's own trigger. */
  readonly anchor?: Menu.Positioner.Props["anchor"];
  readonly className: string;
  readonly children: React.ReactNode;
}

/** Anchored portal, positioner and popup for a menu. */
export function OverlayMenuPopup(props: OverlayMenuPopupProps): React.JSX.Element {
  const ownerWindow = useOwnerWindow();
  const airspaceRef = useAirspaceRegistration();
  const finalFocus = useContext(OverlayFinalFocusContext);
  return (
    <Menu.Portal container={props.container ?? ownerWindow.document.body}>
      <Menu.Positioner
        collisionPadding={useCollisionPadding()}
        className={overlayClassName(undefined)}
        side={props.side}
        sideOffset={props.sideOffset}
        anchor={props.anchor}
      >
        <Menu.Popup
          ref={airspaceRef}
          className={overlayClassName(props.className)}
          finalFocus={finalFocus}
        >
          {props.children}
        </Menu.Popup>
      </Menu.Positioner>
    </Menu.Portal>
  );
}
