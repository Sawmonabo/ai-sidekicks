import { createContext, type Context } from "react";

/** A retained pane keeps edits and snapshots mounted while reads and loading notices wait. */
export const ReadVisibilityContext: Context<boolean> = createContext(true);
