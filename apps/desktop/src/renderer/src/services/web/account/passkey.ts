import {
  type WebAuthnRegistrationOptionsIssueResponse,
  type WebAuthnRegistrationVerifyResponse,
  validateRegistrationResponse,
  validateWebAuthnRegistrationOptionsIssueResponse,
  validateWebAuthnRegistrationVerifyResponse,
} from "@ai-sidekicks/contracts/webauthn/ceremony";
import { verifyRegistration } from "@ai-sidekicks/worker/passkey";

import type { Access } from "./identity.js";
import { Unverified } from "./trust.js";

// A relay can return an enrollment but cannot choose the public key the device signs.
// Check the browser's attestation against this exact ceremony before activation.
export async function register(
  access: Access,
  userHandle: string,
  signal: AbortSignal,
): Promise<{
  readonly transactionId: WebAuthnRegistrationOptionsIssueResponse["transactionId"];
  readonly verified: WebAuthnRegistrationVerifyResponse;
}> {
  const { transactionId, options } = await access.call(
    "webauthn.registrationOptions.issue",
    {},
    validateWebAuthnRegistrationOptionsIssueResponse,
  );
  if (options.rp.id !== location.hostname || options.user.id !== userHandle) throw new Unverified();
  const publicKey = PublicKeyCredential.parseCreationOptionsFromJSON(options);
  const created = await navigator.credentials.create({ publicKey, signal });
  if (!(created instanceof PublicKeyCredential)) throw new Unverified();
  const response = created.toJSON();
  if (!validateRegistrationResponse(response)) throw new Unverified();
  const result: unknown = JSON.parse(
    await verifyRegistration(
      JSON.stringify({
        response,
        expectedChallenge: options.challenge,
        expectedRPID: location.hostname,
        expectedOrigin: [location.origin],
        requireUserVerification: true,
        supportedAlgorithmIDs: options.pubKeyCredParams.map((parameter) => parameter.alg),
      }),
    ),
  );
  if (
    !result ||
    typeof result !== "object" ||
    !("verified" in result) ||
    result.verified !== true ||
    !("credentialId" in result) ||
    result.credentialId !== created.id ||
    !("publicKey" in result) ||
    !result.publicKey ||
    typeof result.publicKey !== "object"
  )
    throw new Unverified();
  const verified = await access.call(
    "webauthn.registration.verify",
    { transactionId, response },
    validateWebAuthnRegistrationVerifyResponse,
  );
  if (
    verified.passkeyId !== created.id ||
    !("coseKey" in result.publicKey) ||
    verified.publicKey.coseKey !== result.publicKey.coseKey ||
    !("coseAlgorithm" in result.publicKey) ||
    verified.publicKey.coseAlgorithm !== result.publicKey.coseAlgorithm
  )
    throw new Unverified();
  return { transactionId, verified };
}
