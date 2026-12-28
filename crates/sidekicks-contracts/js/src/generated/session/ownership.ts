// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Which client can write to a conversation.

/**
 * The current owner's effect on a desktop write.
 */
export type ConversationWriter =
  | "available"
  | "external"
  | "reconciling"
  | "historyUnavailable"
  | "diverged"
  | "unverified";
