// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// What a brokered sign-in attempt answers, shared by the provider sign-in and the hosted account's: how a cancel ended and how a pasted code's submit ended.

/** Every way a cancel ends, in declaration order. */
export const SIGN_IN_ATTEMPT_CANCEL_STATUSES = ["canceled", "notFound"] as const;

/** Every way a code submit ends, in declaration order. */
export const SIGN_IN_CODE_SUBMIT_STATUSES = ["submitted", "mismatched", "notFound"] as const;

/**
 * How a cancel ended. `notFound` covers an attempt that already ended or never existed.
 */
export type SignInAttemptCancelStatus = "canceled" | "notFound";
/**
 * How a code submit ended. `mismatched` is a code whose `state` part names another attempt, so
 * nothing is redeemed; `notFound` covers an attempt that is not waiting for a code.
 */
export type SignInCodeSubmitStatus = "submitted" | "mismatched" | "notFound";
