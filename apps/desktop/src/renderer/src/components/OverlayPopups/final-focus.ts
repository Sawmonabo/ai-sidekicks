import { createContext, type Context } from "react";

type FinalFocus = (() => HTMLElement | false | null) | undefined;

/** Let a group of controls return focus to the field they edit when their popups close. */
export const OverlayFinalFocusContext: Context<FinalFocus> = createContext<FinalFocus>(undefined);
