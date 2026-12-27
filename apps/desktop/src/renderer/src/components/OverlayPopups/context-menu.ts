import type { Menu } from "@base-ui/react/menu";

/** A pointer location or the control that opened the menu. */
export type ContextMenuAnchor = NonNullable<Menu.Positioner.Props["anchor"]>;

/** Secondary clicks open at the pointer. Keyboard presses stay beside the control. */
export function contextMenuAnchor(event: React.MouseEvent<HTMLElement>): ContextMenuAnchor {
  const { clientX, clientY, currentTarget } = event;
  return event.button === 2
    ? { getBoundingClientRect: () => DOMRect.fromRect({ x: clientX, y: clientY }) }
    : currentTarget;
}

/** Leave chords with extra modifiers to their owners. */
export function opensContextMenu(event: React.KeyboardEvent): boolean {
  if (event.ctrlKey || event.altKey || event.metaKey) return false;
  return event.shiftKey ? event.key === "F10" : event.key === "ContextMenu";
}
