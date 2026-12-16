// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The service's sign-in to the hosted account, as the window and the command line see it: start one, hand it a pasted code, cancel it, follow the newest state, sign out, and delete the account.

import type { SiteOrigin } from "../browser.js";
import type { WireInstant } from "../internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse } from "../jsonrpc/streaming.js";
import type { EmptyPayload } from "../method-descriptor.js";
import type { UserId } from "../session/id.js";
import type { SignInAttemptCancelStatus, SignInCodeSubmitStatus } from "../sign-in-attempt.js";

/** The longest sign-in address the service hands back. */
export const ACCOUNT_SIGN_IN_ADDRESS_MAX_LEN = 2048 as const;

/** The longest relay address the Devices page's `Relay address` field sends. */
export const ACCOUNT_RELAY_ADDRESS_MAX_LEN = 2048 as const;

/** The longest sign-in code the person pastes, kept as pasted. */
export const ACCOUNT_SIGN_IN_CODE_MAX_LEN = 256 as const;

/**
 * One sign-in attempt, minted by the service when it starts one; a newer attempt replaces it.
 */
export type AccountSignInAttemptId = string & { readonly __brand: "AccountSignInAttemptId" };
/**
 * How the sign-in comes back to the service: through a one-time loopback listener the browser is
 * sent to, or as a code the person pastes into the command line.
 */
export type AccountSignInWay = "browser" | "pastedCode";
/**
 * Where a waiting sign-in stands: the person is in the browser, or the service is finishing it.
 */
export type AccountSignInStep = "inBrowser" | "finishing";
/**
 * Why the relay signed this machine out, kept until the next sign-in. `unusedSignIn` is the
 * relay ending a sign-in no trade reached in 90 days, never the attempt's own expiry.
 */
export type AccountSignOutCause = "reusedSignIn" | "machineRemoved" | "unusedSignIn";
/**
 * Why a sign-in attempt failed; a cancel is no failure.
 */
export type AccountSignInFailureReason =
  | "declined"
  | "relayUnreachable"
  | "refused"
  | "credentialStoreUnavailable"
  | "passkeyNotVerified"
  | "machineKeyChanged";
/**
 * How the last attempt ended, while signed out: it failed for a reason, or it expired.
 */
export type AccountSignInLastAttempt =
  | {
      outcome: "failed";
      /**
       * Why.
       */
      reason: AccountSignInFailureReason;
    }
  | {
      outcome: "expired";
    };
/**
 * The newest sign-in state, never a queue of them: signed in, signing in, or signed out.
 */
export type AccountSignInState =
  | {
      state: "signedIn";
      /**
       * The relay's `https` origin the service holds, which the window admits as the
       * relay's; `null` while none is set.
       */
      relayOrigin: SiteOrigin | null;
      /**
       * The account.
       */
      userId: UserId;
    }
  | {
      state: "signingIn";
      /**
       * The relay's `https` origin the service holds, which the window admits as the
       * relay's; `null` while none is set.
       */
      relayOrigin: SiteOrigin | null;
      /**
       * The attempt.
       */
      attemptId: AccountSignInAttemptId;
      /**
       * How it comes back.
       */
      way: AccountSignInWay;
      /**
       * The address to open.
       */
      authorizationUrl: string;
      /**
       * When it expires.
       */
      expiresAt: WireInstant;
      /**
       * Where it stands.
       */
      step: AccountSignInStep;
    }
  | {
      state: "signedOut";
      /**
       * The relay's `https` origin the service holds, which the window admits as the
       * relay's; `null` while none is set.
       */
      relayOrigin: SiteOrigin | null;
      /**
       * Why the relay signed this machine out; absent where the person signed out or never
       * signed in.
       */
      cause?: AccountSignOutCause;
      /**
       * How the last attempt ended; absent where none failed or expired since.
       */
      lastAttempt?: AccountSignInLastAttempt;
    };

/**
 * Starts a sign-in to the hosted account.
 */
export interface AccountSignInRequest {
  /**
   * How the sign-in comes back.
   */
  way: AccountSignInWay;
  /**
   * The relay to sign in at, sent only while the machine has none; the service checks it is a
   * relay address.
   */
  relayAddress?: string;
}
/**
 * The started sign-in: its id, the address to open, which holds no secret, and when it expires.
 */
export interface AccountSignInResponse {
  /**
   * The attempt.
   */
  attemptId: AccountSignInAttemptId;
  /**
   * `https://<relay>/oauth/authorize?client_id=…&request_uri=…`.
   */
  authorizationUrl: string;
  /**
   * When the attempt expires.
   */
  expiresAt: WireInstant;
}
/**
 * Hands a pasted code to the attempt waiting for it. `Debug` prints only a marker for the code.
 */
export interface AccountSignInCodeSubmitRequest {
  /**
   * The attempt.
   */
  attemptId: AccountSignInAttemptId;
  /**
   * The code, as the person pasted it: `<state>.<code>`.
   */
  code: string;
}
/**
 * How the code submit ended.
 */
export interface AccountSignInCodeSubmitResponse {
  /**
   * The outcome.
   */
  status: SignInCodeSubmitStatus;
}
/**
 * Cancels one sign-in attempt.
 */
export interface AccountSignInAttemptCancelRequest {
  /**
   * The attempt.
   */
  attemptId: AccountSignInAttemptId;
}
/**
 * How the cancel ended.
 */
export interface AccountSignInAttemptCancelResponse {
  /**
   * The outcome.
   */
  status: SignInAttemptCancelStatus;
}

/** The methods of {@link ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS}, each with its kind. */
export interface AccountSignInMethodDescriptors {
  readonly "account.signIn": {
    readonly method: "account.signIn";
    readonly procedureType: "mutation";
    readonly mutating: true;
  };
  readonly "account.signInCode.submit": {
    readonly method: "account.signInCode.submit";
    readonly procedureType: "mutation";
    readonly mutating: true;
  };
  readonly "account.signInAttempt.cancel": {
    readonly method: "account.signInAttempt.cancel";
    readonly procedureType: "mutation";
    readonly mutating: true;
  };
  readonly "account.signIn.subscribe": {
    readonly method: "account.signIn.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
  };
  readonly "account.signOut": {
    readonly method: "account.signOut";
    readonly procedureType: "mutation";
    readonly mutating: true;
  };
  readonly "account.delete": {
    readonly method: "account.delete";
    readonly procedureType: "mutation";
    readonly mutating: true;
  };
}
/** The params, result and emission types of each method of {@link ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS}. */
export interface AccountSignInMethodTypes {
  readonly "account.signIn": {
    readonly params: AccountSignInRequest;
    readonly result: AccountSignInResponse;
  };
  readonly "account.signInCode.submit": {
    readonly params: AccountSignInCodeSubmitRequest;
    readonly result: AccountSignInCodeSubmitResponse;
  };
  readonly "account.signInAttempt.cancel": {
    readonly params: AccountSignInAttemptCancelRequest;
    readonly result: AccountSignInAttemptCancelResponse;
  };
  readonly "account.signIn.subscribe": {
    readonly params: EmptyPayload;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: AccountSignInState;
  };
  readonly "account.signOut": { readonly params: EmptyPayload; readonly result: EmptyPayload };
  readonly "account.delete": { readonly params: EmptyPayload; readonly result: EmptyPayload };
}
/** The service's sign-in to the hosted account, its sign-out and the account's deletion. */
export const ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS: AccountSignInMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "account.signIn": /* @__PURE__ */ Object.freeze({
      method: "account.signIn",
      procedureType: "mutation",
      mutating: true,
    }),
    "account.signInCode.submit": /* @__PURE__ */ Object.freeze({
      method: "account.signInCode.submit",
      procedureType: "mutation",
      mutating: true,
    }),
    "account.signInAttempt.cancel": /* @__PURE__ */ Object.freeze({
      method: "account.signInAttempt.cancel",
      procedureType: "mutation",
      mutating: true,
    }),
    "account.signIn.subscribe": /* @__PURE__ */ Object.freeze({
      method: "account.signIn.subscribe",
      procedureType: "subscription",
      mutating: false,
    }),
    "account.signOut": /* @__PURE__ */ Object.freeze({
      method: "account.signOut",
      procedureType: "mutation",
      mutating: true,
    }),
    "account.delete": /* @__PURE__ */ Object.freeze({
      method: "account.delete",
      procedureType: "mutation",
      mutating: true,
    }),
  });
