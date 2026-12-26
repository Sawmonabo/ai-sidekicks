// The brokered sign-in and the non-interactive token registration: what each call answers,
// and what the page holds while it is in flight.
//
// A flow ending is never a verdict that the account is authenticated, so every settled arm
// is a state of the flow and the page learns the account's fate by re-reading the registry.
// A token exists here only for the length of one registration call, never in a state.

import { foldName } from "@ai-sidekicks/contracts/name-fold";
import type {
  BillingMode,
  ProviderAccount,
  ProviderAccountId,
} from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type {
  ProviderAccountCurrentUpdateResponse,
  ProviderAccountProbeResponse,
} from "@ai-sidekicks/contracts/provider/account/methods";
import {
  PROVIDER_ACCOUNT_DISPLAY_LABEL_TAKEN_CODE,
  type ProviderAccountRegisterRequest,
  type ProviderAccountRegisterResponse,
  type ProviderAccountSignInAttemptCancelResponse,
  type ProviderAccountSignInRequest,
  type ProviderAccountSignInResponse,
  type ProviderAccountSignInCodeSubmitRequest,
  type ProviderAccountSignInCodeSubmitResponse,
} from "@ai-sidekicks/contracts/provider/account/sign-in";

import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { ProviderSignInCompletion } from "#renderer/services/provider-accounts/deliveries.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";

/** A live sign-in, owned by the control that started it. */
export interface ProviderSignInStartOutcome extends PendingSignIn {
  readonly kind: "live";
  readonly attempt: ProviderAccountSignInResponse;
}

/** The browser handoff is held only while this window's sign-in is open. */
export type ProviderSignInFlowState =
  | { readonly kind: "idle" }
  | (PendingSignIn & { readonly kind: "starting" })
  | ProviderSignInStartOutcome
  | (PendingSignIn & {
      readonly kind: "canceling";
      readonly attempt: ProviderAccountSignInResponse;
    })
  | { readonly kind: "expired"; readonly target: ProviderAccountSignInRequest }
  | {
      readonly kind: "unfinished";
      readonly target: ProviderAccountSignInRequest;
      readonly failureReason: string | undefined;
    };

/** When an attempt might have ended without a notice, keep listening and offer a restart. */
interface PendingSignIn {
  readonly target: ProviderAccountSignInRequest;
  readonly recovery?: "reopened" | "codeNotSent" | "settling" | undefined;
  readonly hasShownChallenge?: boolean;
}

/** The state a flow starts in and returns to. */
export const IDLE_PROVIDER_SIGN_IN_FLOW: ProviderSignInFlowState = { kind: "idle" };

/** What a token registration did, as far as this page may claim. */
export type TokenRegistrationOutcome =
  | { readonly kind: "idle" }
  | { readonly kind: "submitting" }
  | { readonly kind: "registered"; readonly account: ProviderAccountRegisterResponse["account"] }
  | { readonly kind: "refused"; readonly refusal: Refusal };

/** Start a provider's own sign-in, for a new account or an existing one. */
export type ProviderAccountSignInCall = (
  request: ProviderAccountSignInRequest,
) => Promise<ProviderAccountSignInResponse>;

/** Submit one pasted code for a prompt the service reported. */
export type ProviderSignInCodeCall = (
  request: ProviderAccountSignInCodeSubmitRequest,
) => Promise<ProviderAccountSignInCodeSubmitResponse>;

/** Cancel a pending attempt. */
export type ProviderAccountSignInCancelCall = (request: {
  readonly attemptId: string;
}) => Promise<ProviderAccountSignInAttemptCancelResponse>;

/** Register an account or replace the pasted token of an existing one. */
export type ProviderAccountRegisterCall = (
  request: ProviderAccountRegisterRequest,
) => Promise<ProviderAccountRegisterResponse>;

/** Check the account now, reusing the last read where the service considers it fresh. */
export type ProviderAccountProbeCall = (request: {
  readonly accountId: ProviderAccountId;
}) => Promise<ProviderAccountProbeResponse>;

/** Make an account its provider's default. */
export type ProviderAccountSetCurrentCall = (request: {
  readonly accountId: ProviderAccountId;
}) => Promise<ProviderAccountCurrentUpdateResponse>;

/** A provider registration or an existing account, identified without a credential. */
export function signInTargetKey(target: ProviderAccountSignInRequest): string {
  return "accountId" in target ? target.accountId : "provider:" + target.provider;
}

/** Start a brokered sign-in, keeping the request beside the live attempt for a retry. */
export async function startProviderSignIn(
  signIn: ProviderAccountSignInCall,
  target: ProviderAccountSignInRequest,
): Promise<ProviderSignInStartOutcome> {
  return { kind: "live", target, attempt: await signIn(target) };
}

/** Canceled and successful flows leave no card. The registry alone reports account health. */
export function flowAfterSignInCompleted(
  completion: Pick<ProviderSignInCompletion, "outcome" | "failureReason">,
  target: ProviderAccountSignInRequest,
): ProviderSignInFlowState {
  if (completion.outcome === "expired") return { kind: "expired", target };
  return completion.outcome === "failed"
    ? { kind: "unfinished", target, failureReason: completion.failureReason }
    : IDLE_PROVIDER_SIGN_IN_FLOW;
}

/** The outcome a form starts in and returns to. Shared so it has one spelling. */
export const IDLE_TOKEN_REGISTRATION: TokenRegistrationOutcome = { kind: "idle" };

/** The subsystem name the refusals the form raises on its own carry. */
export const TOKEN_REGISTRATION_REFUSAL_ORIGIN = "provider-account-registration";

/** The code a rejected registration that carried none of its own is reported under. */
const REGISTRATION_FAILED_CODE = "registration-failed";

/** The code the form refuses a blank name under. */
const REGISTRATION_LABEL_BLANK_CODE = "registration-label-blank";

/** The three fields a registration needs beside the write-only token. */
export interface AdmittedRegistrationFields {
  readonly provider: ProviderId;
  readonly displayLabel: string;
  readonly billingMode: BillingMode;
}

/** What the form's own fields amount to: a request it can send, or a refusal to show. */
export type RegistrationFieldReading =
  | { readonly kind: "admitted"; readonly fields: AdmittedRegistrationFields }
  | { readonly kind: "refused"; readonly refusal: Refusal };

/**
 * Read the form's ordinary fields, before anything is sent and before the token is read.
 *
 * Runs before the token exists in the submit handler, so a refused name cannot discard a typed
 * credential. The name is trimmed and required, and differs from that provider's other account
 * names compared by `foldName`, as the service compares them; a name of only spaces passes the
 * browser's `required` check and is refused here. The refusal never echoes the name, which is user
 * content. The form asks nothing about billing, so an admitted account's billing is `unknown`.
 * `providerName` is the provider's name as the service's list gives it, which a refusal names.
 */
export function readRegistrationFields(
  typed: {
    readonly displayLabel: string;
    readonly provider: ProviderId;
    readonly providerName: string;
  },
  accounts: readonly ProviderAccount[],
): RegistrationFieldReading {
  const displayLabel = typed.displayLabel.trim();
  if (displayLabel === "") {
    return {
      kind: "refused",
      refusal: refuse(
        TOKEN_REGISTRATION_REFUSAL_ORIGIN,
        REGISTRATION_LABEL_BLANK_CODE,
        "Name this account.",
      ),
    };
  }
  const comparedName = foldName(displayLabel);
  const isTaken = accounts.some(
    (account) =>
      account.provider === typed.provider &&
      account.displayLabel !== undefined &&
      foldName(account.displayLabel) === comparedName,
  );
  if (isTaken) {
    return {
      kind: "refused",
      refusal: refuse(
        TOKEN_REGISTRATION_REFUSAL_ORIGIN,
        PROVIDER_ACCOUNT_DISPLAY_LABEL_TAKEN_CODE,
        takenNameLine(typed.providerName),
      ),
    };
  }
  return {
    kind: "admitted",
    fields: { provider: typed.provider, displayLabel, billingMode: "unknown" },
  };
}

/**
 * The line under the `Name` field for a refusal of the name, or `undefined` for any other
 * refusal. The service refusing a name another account of the provider named `providerName` has
 * reads as the form's own check does, never in the service's words.
 */
export function nameRefusalLine(refusal: Refusal, providerName: string): string | undefined {
  if (refusal.code === REGISTRATION_LABEL_BLANK_CODE) {
    return refusal.detail;
  }
  if (refusal.code === PROVIDER_ACCOUNT_DISPLAY_LABEL_TAKEN_CODE) {
    return takenNameLine(providerName);
  }
  return undefined;
}

/**
 * Submit a registration, optionally carrying the one write-only token member.
 *
 * The caller composes the whole request, which keeps the token's lifetime inside its submit
 * handler; the outcome carries the account only, as the reply does. A rejected call answers
 * `refused` with the service's own words, so the form's control comes back.
 */
export async function submitTokenRegistration(
  register: ProviderAccountRegisterCall,
  request: ProviderAccountRegisterRequest,
): Promise<TokenRegistrationOutcome> {
  try {
    return { kind: "registered", account: (await register(request)).account };
  } catch (error) {
    return {
      kind: "refused",
      refusal: coerceToRefusal(error, TOKEN_REGISTRATION_REFUSAL_ORIGIN, REGISTRATION_FAILED_CODE),
    };
  }
}

function takenNameLine(providerName: string): string {
  return `Another ${providerName} account already has this name.`;
}
