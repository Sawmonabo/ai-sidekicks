import { useContext } from "react";
import { WindowInsetsContext } from "../OwnerWindow/context.js";

// Base UI uses this gap on all four edges of the viewport.
const GAP = 5;

/** Keep Base UI's default spacing around each inset as it flips and sizes the popup. */
export function useCollisionPadding():
  | { top: number; bottom: number; left: number; right: number }
  | undefined {
  const { top, bottom } = useContext(WindowInsetsContext);
  return top || bottom
    ? { top: top + GAP, bottom: bottom + GAP, left: GAP, right: GAP }
    : undefined;
}
