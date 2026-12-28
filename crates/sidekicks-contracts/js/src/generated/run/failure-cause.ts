// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Why a run failed, as `agent.run.failed` records it: one closed union of causes, each provider's own normalized into it by its driver.

import type { CredentialGeneration, ProviderAccountId } from "../provider/account/record.js";
import type { ProviderUsageLimitResetBoundary } from "../provider/driver/usage-limit.js";
import type { ProviderId } from "../provider/id.js";

/**
 * Who ended a refused turn: the provider, whose cause the driver normalized, or the app's own
 * refusal.
 */
export type RunRefusedOrigin = "provider" | "daemon";
/**
 * Why the cut of a turn too long for the context window did not land, as a closed cause the
 * window words for itself.
 */
export type TooLongTurnCutFailureCause =
  | "cutRefused"
  | "processEnded"
  | "anotherCutUnderWay"
  | "turnUnnamed"
  | "requestFailed";
/**
 * Whose account reached a workspace spending cap or ran out of workspace credits.
 */
export type UsageWorkspaceRole = "owner" | "member";
/**
 * Why a run failed, on `agent.run.failed`, discriminated on `cause`: the refusal, the provider's
 * usage limit, the provider's spent retries, a setup gate's failure, a turn too long for the
 * context window, no flex capacity for a turn on flex, a failed model retry, or a helper's
 * lead's process ending. A failed model retry draws its intervention's receipt.
 */
export type RunFailureCause =
  | {
      cause: "refused";
      /**
       * Who ended the turn.
       */
      origin: RunRefusedOrigin;
      /**
       * The refusing model.
       */
      model: string;
      /**
       * The provider's own sentence, where it sent one.
       */
      sentence?: string;
      /**
       * The provider's explanation, shown verbatim, where it sent one.
       */
      explanation?: string;
      /**
       * The provider's open safety category, such as `cyber`, where it sent one.
       */
      safetyCategory?: string;
    }
  | {
      cause: "planAllowanceExhausted";
      /**
       * Always `provider`.
       */
      origin: "provider";
      /**
       * The account whose allowance is spent.
       */
      providerAccountId: ProviderAccountId;
      /**
       * The account's credential generation when the limit was met.
       */
      credentialGeneration: CredentialGeneration;
      /**
       * The spent allowance's usage window ID, when the provider identified it.
       */
      limitId?: string;
      /**
       * An explicit workspace usage limit. Absent for an ordinary plan limit.
       */
      workspaceRole?: UsageWorkspaceRole;
      /**
       * When the spent window resets; absent when no reset instant was known.
       */
      resetBoundary?: ProviderUsageLimitResetBoundary;
    }
  | {
      cause: "workspaceCreditsDepleted";
      /**
       * Always `provider`.
       */
      origin: "provider";
      /**
       * The payer on the request that failed.
       */
      providerAccountId: ProviderAccountId;
      /**
       * The credential that received the notice.
       */
      credentialGeneration: CredentialGeneration;
      /**
       * The provider's distinction between owners and members.
       */
      workspaceRole: UsageWorkspaceRole;
    }
  | {
      cause: "retriesExhausted";
      /**
       * The provider that exhausted its retries, preserved even if the session moves.
       */
      provider: ProviderId;
      /**
       * Always `provider`.
       */
      origin: "provider";
    }
  | {
      cause: "fasterModelRetryFailed";
      /**
       * Always `daemon`.
       */
      origin: "daemon";
    }
  | {
      cause: "setupFailed";
      /**
       * Always `daemon`.
       */
      origin: "daemon";
      /**
       * The gate's error code, such as `workspace.executionRoot.unresolved`.
       */
      code?: string;
      /**
       * The gate's own words.
       */
      message: string;
    }
  | {
      cause: "contextWindowExceeded";
      /**
       * Always `provider`.
       */
      origin: "provider";
      /**
       * The queue item of the message the provider names the refused turn by, which the failed
       * send lines up under: the turn's opening, or, where several messages went to the
       * provider as one, the last of them; absent where it names none.
       */
      returnedMessageId?: string;
      /**
       * Present exactly when the provider's conversation still holds the refused turn, the
       * cut not having landed: why, with the provider's own words where it gave them.
       */
      cutFailure?: TooLongTurnCutFailure;
    }
  | {
      cause: "flexCapacityUnavailable";
      /**
       * The tier that was unavailable, used to retry the original request.
       */
      outputSpeed: string;
      /**
       * The provider's ordinary tier, offered for one turn only.
       */
      standardOutputSpeed: string;
      /**
       * Always `provider`.
       */
      origin: "provider";
    }
  | {
      cause: "leadProcessEnded";
      /**
       * Always `daemon`.
       */
      origin: "daemon";
    };

/**
 * The cut of a turn too long for the context window that did not land: its closed cause, and
 * the provider's own words where it gave them.
 */
export interface TooLongTurnCutFailure {
  /**
   * Why the cut did not land.
   */
  cause: TooLongTurnCutFailureCause;
  /**
   * The provider's own words, where it gave them.
   */
  providerFailureDetail?: string;
}

export {
  validateRunFailureCause,
  validateRunRefusedOrigin,
  validateTooLongTurnCutFailure,
  validateTooLongTurnCutFailureCause,
  validateUsageWorkspaceRole,
} from "../checks/run/failure-cause.js";
