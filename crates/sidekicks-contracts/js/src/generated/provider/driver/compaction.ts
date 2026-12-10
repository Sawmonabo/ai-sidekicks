// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The answer to a person's compaction of a session's conversation, composed by the daemon from the wait's own end: applied, held behind a running turn, refused before anything was sent, or failed once sent or once its write failed; and the refused or failed end alone, which a held compaction's queue item reads as when it did not compact.

import type { QueueItemId } from "../../run/queue.js";

/**
 * The answer to `session.context.compact`: `applied` only after the provider's compaction was
 * seen, `held` when it waits on the lead's queue for the running turn's end, `refused` when
 * nothing was sent, `failed` when it was sent, or its write failed, and nothing was compacted.
 */
export type SessionContextCompactResponse =
  | {
      status: "applied";
    }
  | {
      status: "held";
      /**
       * The waiting item.
       */
      queueItemId: QueueItemId;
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
       * The provider's own words where it gave a reason, its framing taken off by the
       * driver.
       */
      detail?: string;
    };
/**
 * How a compaction that did not compact ended, as the answer's own `refused` and `failed`
 * arms say it: what a held compaction's item reads once its compaction was refused or failed.
 */
export type CompactionNotApplied =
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
       * The provider's own words where it gave a reason, its framing taken off by the
       * driver.
       */
      detail?: string;
    };

export { validateCompactionNotApplied } from "../../checks/provider/driver/compaction.js";
