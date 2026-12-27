// A popover's portal, positioner and popup, registered in the window's airspace. `Popover.Root`,
// the trigger, the offset and the popup's `id` stay with the caller (a trigger names the popup
// through `aria-controls`).

import { Popover } from "@base-ui/react/popover";
import { useContext } from "react";

import { useAirspaceRegistration } from "#renderer/hooks/useAirspaceRegistration.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { OverlayFinalFocusContext } from "./final-focus.js";
import { useCollisionPadding } from "./useCollisionPadding.js";
import { overlayClassName } from "./overlay-class-name.js";

/** Props for `OverlayPopoverPopup`. */
export interface OverlayPopoverPopupProps {
  /** Where the popup portals. The frame's overlay root; `undefined` is its own window's body. */
  readonly container?: HTMLElement | null | undefined;
  /** A retained form outside the frame follows the frame's interaction lock. */
  readonly inert?: boolean;
  /** Preferred side of the anchor, subject to the room in the window. */
  readonly side?: Popover.Positioner.Props["side"];
  /** Distance from the anchor, in pixels, as the positioner takes it. */
  readonly sideOffset?: number | undefined;
  /** The popup's own id, where a trigger names it. */
  readonly popupId?: string | undefined;
  readonly className: string;
  readonly children: React.ReactNode;
}

/** Anchored portal, positioner and popup for a popover. */
export function OverlayPopoverPopup(props: OverlayPopoverPopupProps): React.JSX.Element {
  const ownerWindow = useOwnerWindow();
  const airspaceRef = useAirspaceRegistration();
  const finalFocus = useContext(OverlayFinalFocusContext);
  return (
    <Popover.Portal container={props.container ?? ownerWindow.document.body} inert={props.inert}>
      <Popover.Positioner
        collisionPadding={useCollisionPadding()}
        className={overlayClassName(undefined)}
        side={props.side}
        sideOffset={props.sideOffset}
      >
        <Popover.Popup
          ref={airspaceRef}
          finalFocus={finalFocus}
          id={props.popupId}
          className={overlayClassName(props.className)}
        >
          {props.children}
        </Popover.Popup>
      </Popover.Positioner>
    </Popover.Portal>
  );
}
