import { createContext } from "react";

/** Rows about to be undone stay readable, selectable and pressable during a resend. */
export const DimmedRowsContext: React.Context<ReadonlySet<string> | undefined> = createContext<
  ReadonlySet<string> | undefined
>(undefined);
