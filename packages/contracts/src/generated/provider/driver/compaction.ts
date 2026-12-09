// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The answer to a person's compaction of a session's conversation, composed by the daemon from the wait's own end: applied, refused before anything was sent, or failed after it was sent.

/**
 * The answer to `session.context.compact`: `applied` only after the provider's compaction was
 * seen, `refused` when nothing was sent, `failed` when it was sent and nothing was compacted.
 */
export type SessionContextCompactResponse =
  | {
      status: "applied";
    }
  | {
      status: "refused";
      /**
       * Why.
       */
      reason: "commandAbsent" | "noConversation";
    }
  | {
      status: "failed";
      /**
       * Why.
       */
      reason: "bindingLost" | "providerError" | "notCompacted" | "nothingToCompact";
      /**
       * The provider's own words where it gave a reason, its framing taken off by the driver.
       */
      detail?: string;
    };
