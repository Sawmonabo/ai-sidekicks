import { type Context, createContext } from "react";

/** The active chooser is drawn once, in its requesting form or the window's folder dialog. */
export const MachineFolderView: Context<React.JSX.Element | null> =
  createContext<React.JSX.Element | null>(null);
