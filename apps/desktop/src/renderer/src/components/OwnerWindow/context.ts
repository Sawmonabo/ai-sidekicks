import { createContext, type Context } from "react";

/**
 * The window the tree below is drawn in, provided by `OwnerWindowProvider`; `undefined` outside
 * any, where the global is it.
 */
export const OwnerWindowContext: Context<Window | undefined> = createContext<Window | undefined>(
  undefined,
);

/** One primary pointer reading for all controls, including those in portals. */
export const CoarsePointerContext: Context<boolean> = createContext(false);

/** Extra clearance above and below anchored popups in the visible viewport, in CSS pixels. */
export const WindowInsetsContext: Context<{
  top: number;
  bottom: number;
  isKeyboardVisible: boolean;
}> = createContext({
  top: 0,
  bottom: 0,
  isKeyboardVisible: false,
});
