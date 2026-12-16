import { createContext, type Context } from "react";

/** The overflow popup while open. Each chip moves only its trigger into it. */
export const ComposerChipOverflow: Context<HTMLElement | null> = createContext<HTMLElement | null>(
  null,
);
