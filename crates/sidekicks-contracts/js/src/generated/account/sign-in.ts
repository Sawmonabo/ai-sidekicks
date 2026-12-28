// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The service's sign-in to the hosted account, as the window and the command line see it: start one, hand it a pasted code, cancel it, follow the newest state, sign out, and delete the account.

import type { SiteOrigin } from "../browser.js";
import type { LinkAddress, LinkDigits } from "../device.js";
import type { WireInstant } from "../internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse } from "../jsonrpc/streaming.js";
import type { EmptyPayload } from "../method-descriptor.js";
import type { UserId } from "../session/id.js";
import type { SignInAttemptCancelStatus, SignInCodeSubmitStatus } from "../sign-in-attempt.js";
import type { TrustStatementHash } from "../trust-statement.js";

/** Days a sign-in can go unused before its next trade signs the machine out. */
export const UNUSED_SIGN_IN_DAYS = 90 as const;

/** Explains a decline on the approval page. */
export const ACCOUNT_SIGN_IN_DECLINED = "The sign-in was declined in the browser" as const;

/** Explains a connection failure during sign-in. */
export const ACCOUNT_RELAY_UNREACHABLE = "The relay cannot be reached" as const;

/** Explains a refused request or code. */
export const ACCOUNT_SIGN_IN_REFUSED = "The relay refused the sign-in" as const;

/** Names the next step when the service cannot keep the sign-in. */
export const ACCOUNT_CREDENTIAL_STORE_UNAVAILABLE =
  "This computer's keychain is locked · Unlock it, then try again" as const;

/** Explains a failed verification of the passkey's assertion. */
export const ACCOUNT_PASSKEY_NOT_VERIFIED = "The passkey could not be checked" as const;

/** Names the way to replace a changed key. */
export const ACCOUNT_MACHINE_KEY_CHANGED =
  "This computer's key changed · Sign in to replace it" as const;

/** Explains why a timed-out attempt ended. */
export const ACCOUNT_SIGN_IN_EXPIRED = "The sign-in page expired" as const;

/** Heading for the reason a sign-in failed. */
export const ACCOUNT_SIGN_IN_UNFINISHED = "Sign-in did not finish" as const;

/** Explains why a pasted code left the attempt waiting. */
export const ACCOUNT_SIGN_IN_CODE_MISMATCHED = "That code is from another sign-in" as const;

/** Prompts for the waiting attempt's own code. */
export const ACCOUNT_SIGN_IN_CODE_RETRY = "Paste the code the sign-in page showed" as const;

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
 * sent to, or as a code the person pastes where they started the sign-in.
 */
export type AccountSignInWay = "browser" | "pastedCode";
/**
 * Where a sign-in began, so the code page can name the place to paste the code.
 */
export type AccountSignInSource = "app" | "commandLine";
/**
 * A started sign-in or the relay's refusal before it issued a sign-in address.
 */
export type AccountSignInResponse =
  | {
      status: "started";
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
  | {
      status: "failed";
      /**
       * Why the sign-in failed.
       */
      reason: AccountSignInFailureReason;
    };
/**
 * Where a waiting sign-in stands: the person is in the browser, or the service is finishing it.
 */
export type AccountSignInStep = "inBrowser" | "finishing";
/**
 * The public progress of a link. The service never publishes the link itself.
 */
export type AccountLinkProgress =
  | {
      step: "redeeming";
    }
  | {
      step: "confirm";
      /**
       * The device that needs to confirm.
       */
      linkingName: string;
      /**
       * Compare these digits on both devices.
       */
      digits: LinkDigits;
    }
  | {
      step: "finishing";
    };
/**
 * Why the relay signed this machine out, kept until the next sign-in. `unusedSignIn` is the
 * relay ending a sign-in no trade reached in 90 days, never the attempt's own expiry.
 */
export type AccountSignOutCause =
  | "machineKeyChanged"
  | "reusedSignIn"
  | "machineRemoved"
  | "unusedSignIn";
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
      outcome: "linkExpired";
    }
  | {
      outcome: "linkFailed";
      /**
       * Why the sign-in failed.
       */
      reason: AccountSignInFailureReason;
    }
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
 * The latest state of the account and its one sign-in or linking attempt.
 */
export type AccountSignInState =
  | {
      state: "signedIn";
      /**
       * The HTTPS origin for this attempt or the saved origin, null when neither exists.
       * The service saves a proposed origin only after the first successful sign-in.
       */
      relayOrigin: SiteOrigin | null;
      /**
       * The account.
       */
      userId: UserId;
      /**
       * The last name verified with the signed-in account.
       */
      displayName: string;
    }
  | {
      state: "linking";
      /**
       * The HTTPS origin for this attempt or the saved origin, null when neither exists.
       * The service saves a proposed origin only after the first successful sign-in.
       */
      relayOrigin: SiteOrigin | null;
      /**
       * The same attempt id used for cancellation in a browser sign-in.
       */
      attemptId: AccountSignInAttemptId;
      /**
       * Where the link stands.
       */
      progress: AccountLinkProgress;
    }
  | {
      state: "signingIn";
      /**
       * The HTTPS origin for this attempt or the saved origin, null when neither exists.
       * The service saves a proposed origin only after the first successful sign-in.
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
       * The HTTPS origin for this attempt or the saved origin, null when neither exists.
       * The service saves a proposed origin only after the first successful sign-in.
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
   * The client that started the sign-in.
   */
  startedFrom: AccountSignInSource;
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
 * A link pasted into the local console. The fragment stays on this computer.
 */
export interface AccountSignInLinkRequest {
  /**
   * The link supplied by a signed-in device.
   */
  link: LinkAddress;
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
/**
 * The hosted account selected before confirmation. Only the local service checks this pair.
 */
export interface AccountSelection {
  /**
   * The issuer where the selected account is registered.
   */
  expectedRelayOrigin: SiteOrigin;
  /**
   * The selected account at that issuer.
   */
  expectedUserId: UserId;
}
/**
 * The facts shown for one active passkey. The credential itself stays in the service.
 */
export interface AccountPasskey {
  /**
   * The exact signed addition, even if a removed credential id is later reused.
   */
  addition: TrustStatementHash;
  /**
   * The platform recorded when the passkey joined.
   */
  platform: string;
  /**
   * When the addition was signed.
   */
  addedAt: WireInstant;
  /**
   * The name at revocation of a device that signed this addition.
   */
  revokedDevice?: string;
}
/**
 * The signed-in account's active passkeys at one verified chain head.
 */
export interface AccountPasskeyListResponse {
  /**
   * The head against which the person can confirm removal.
   */
  head: TrustStatementHash;
  /**
   * Active passkeys in addition order.
   */
  passkeys: AccountPasskey[];
}
/**
 * Remove the exact addition the person confirmed, with the same last-passkey warning.
 */
export interface AccountPasskeyRemoveRequest {
  /**
   * The confirmed user at the original issuer.
   */
  account: AccountSelection;
  /**
   * The head at confirmation.
   */
  head: TrustStatementHash;
  /**
   * The confirmed addition, never a credential or private key.
   */
  addition: TrustStatementHash;
}

export { validateAccountSelection } from "../checks/account/sign-in.js";

/** The methods of {@link ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS}, each with its kind. */
export interface AccountSignInMethodDescriptors {
  readonly "account.signIn": {
    readonly method: "account.signIn";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "account.signIn.link": {
    readonly method: "account.signIn.link";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "account.signInCode.submit": {
    readonly method: "account.signInCode.submit";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "account.signInAttempt.cancel": {
    readonly method: "account.signInAttempt.cancel";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "account.signIn.subscribe": {
    readonly method: "account.signIn.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "account.passkey.list": {
    readonly method: "account.passkey.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "account.passkey.remove": {
    readonly method: "account.passkey.remove";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "account.signOut": {
    readonly method: "account.signOut";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "account.delete": {
    readonly method: "account.delete";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS}. */
export interface AccountSignInMethodTypes {
  readonly "account.signIn": {
    readonly params: AccountSignInRequest;
    readonly result: AccountSignInResponse;
  };
  readonly "account.signIn.link": {
    readonly params: AccountSignInLinkRequest;
    readonly result: EmptyPayload;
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
  readonly "account.passkey.list": {
    readonly params: AccountSelection;
    readonly result: AccountPasskeyListResponse;
  };
  readonly "account.passkey.remove": {
    readonly params: AccountPasskeyRemoveRequest;
    readonly result: EmptyPayload;
  };
  readonly "account.signOut": { readonly params: EmptyPayload; readonly result: EmptyPayload };
  readonly "account.delete": { readonly params: AccountSelection; readonly result: EmptyPayload };
}
/** The service's sign-in to the hosted account, its sign-out and the account's deletion. */
export const ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS: AccountSignInMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "account.signIn": /* @__PURE__ */ Object.freeze({
      method: "account.signIn",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "account.signIn.link": /* @__PURE__ */ Object.freeze({
      method: "account.signIn.link",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "account.signInCode.submit": /* @__PURE__ */ Object.freeze({
      method: "account.signInCode.submit",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "account.signInAttempt.cancel": /* @__PURE__ */ Object.freeze({
      method: "account.signInAttempt.cancel",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "account.signIn.subscribe": /* @__PURE__ */ Object.freeze({
      method: "account.signIn.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "account.passkey.list": /* @__PURE__ */ Object.freeze({
      method: "account.passkey.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "account.passkey.remove": /* @__PURE__ */ Object.freeze({
      method: "account.passkey.remove",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "account.signOut": /* @__PURE__ */ Object.freeze({
      method: "account.signOut",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "account.delete": /* @__PURE__ */ Object.freeze({
      method: "account.delete",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
