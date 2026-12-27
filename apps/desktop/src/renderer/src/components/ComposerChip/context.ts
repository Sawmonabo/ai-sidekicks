import { createContext, type Context, type RefObject } from "react";

/** The overflow popup while open. Each chip moves only its trigger into it. */
export const ComposerChipOverflow: Context<HTMLElement | null> = createContext<HTMLElement | null>(
  null,
);

/** A menu opened from the palette needs the visible trigger when its chip is folded. */
export const FoldedChipAnchor: Context<RefObject<HTMLButtonElement | null> | undefined> =
  createContext<RefObject<HTMLButtonElement | null> | undefined>(undefined);
