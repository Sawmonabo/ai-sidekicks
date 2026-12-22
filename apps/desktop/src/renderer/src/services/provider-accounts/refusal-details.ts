// The named members two account-plane refusals carry, read as the refusing method's own types: the
// remedy a refused default move names, and why the keychain would not seal a pasted token. A
// refusal of another code carries neither, and still renders its code and sentence.

import type { ProviderCredentialRemedy } from "@ai-sidekicks/contracts/provider/account/record";
import type { RefusalCode } from "@ai-sidekicks/contracts/jsonrpc/refusal";
import { PROVIDER_ACCOUNT_NOT_AUTHENTICATED_CODE } from "@ai-sidekicks/contracts/provider/account/methods";
import type { KeychainRefusalCause } from "@ai-sidekicks/contracts/keychain";
import { PROVIDER_ACCOUNT_CREDENTIAL_SEAL_REFUSED_CODE } from "@ai-sidekicks/contracts/provider/account/sign-in";

import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";

/**
 * The remedy a refused `provider.account.current.update` names for its account, where it names
 * one.
 */
export function readCarriedLoginRemedy(
  refusal: ExtendedRefusal,
): ProviderCredentialRemedy | undefined {
  return refusal.code === PROVIDER_ACCOUNT_NOT_AUTHENTICATED_CODE ||
    refusal.code === "provider.account.credentialHome.unavailable"
    ? (refusal.remedy as ProviderCredentialRemedy | undefined)
    : undefined;
}

/** Why the keychain refused to seal a pasted token, where the refusal says so. */
export function readKeychainRefusalCause(
  refusal: ExtendedRefusal,
): KeychainRefusalCause | undefined {
  return refusal.code === PROVIDER_ACCOUNT_CREDENTIAL_SEAL_REFUSED_CODE
    ? (refusal.cause as KeychainRefusalCause | undefined)
    : undefined;
}

const PROVIDER_UNAVAILABLE_CODE: RefusalCode = "provider.unavailable";

/** Only a driver's own failure words may accompany an unfinished sign-in. */
export function readSignInFailure(
  refusal: ExtendedRefusal,
): { failureReason: string | undefined } | undefined {
  return refusal.code === PROVIDER_ACCOUNT_NOT_AUTHENTICATED_CODE ||
    refusal.code === PROVIDER_UNAVAILABLE_CODE
    ? { failureReason: refusal.providerFailureDetail }
    : undefined;
}
