import { Menu } from "@base-ui/react/menu";
import type { MoveChoice } from "#renderer/lib/reorder-drag.js";
import { OverlayMenuPopup } from "./OverlayMenuPopup.js";

/** The moves already offered by a grip, available as presses on a touch screen. */
export function MoveMenuPopup({
  choices,
  anchor,
  side,
}: {
  readonly choices: readonly MoveChoice[];
  readonly side?: Menu.Positioner.Props["side"];
  readonly anchor?: Menu.Positioner.Props["anchor"];
}): React.JSX.Element {
  return (
    <OverlayMenuPopup anchor={anchor} side={side} className="meridian-move-menu">
      {choices.map(({ label, move }) => (
        <Menu.Item key={label} className="meridian-move-menu__row" disabled={!move} onClick={move}>
          {label}
        </Menu.Item>
      ))}
    </OverlayMenuPopup>
  );
}
