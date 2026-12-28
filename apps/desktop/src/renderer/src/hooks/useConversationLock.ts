import { createContext, useContext, type Context } from "react";

import type { ConversationStatus } from "@ai-sidekicks/contracts/session/directory";

type ConversationLock = ConversationStatus | { readonly writer: "readOnly" };

/** One reading from the session's directory entry, shared by all visible rows and controls. */
export const ConversationLockContext: Context<ConversationLock | undefined> = createContext<
  ConversationLock | undefined
>(undefined);

/** A writer can hold the conversation even while its terminal is idle. */
export function useConversationLock(): ConversationLock | undefined {
  const status = useContext(ConversationLockContext);
  return status?.writer === "available" ? undefined : status;
}
