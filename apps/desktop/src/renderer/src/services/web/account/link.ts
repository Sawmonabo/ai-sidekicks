import {
  LINK_LIFETIME_SECONDS,
  PAIRING_ID_MAX_LEN,
  type DeviceLinkRedeemRequest,
  type TrustedMachineKey,
  validateDeviceLinkClaimResponse,
  validateDeviceLinkRedeemResponse,
} from "@ai-sidekicks/contracts/device";
import type { IdentityPublicKey } from "@ai-sidekicks/contracts/trust-statement";
import {
  type WebAuthnAuthenticationVerifyResponse,
  validateAuthenticationResponse,
  validateWebAuthnAuthenticationOptionsIssueResponse,
  validateWebAuthnAuthenticationVerifyResponse,
} from "@ai-sidekicks/contracts/webauthn/ceremony";

import {
  base64,
  canonical,
  challenge,
  comparison,
  decoded,
  digest,
  hex,
  urlText,
} from "../encoding.js";
import type { BrowserKeys } from "#renderer/store/persistence/web-account.js";
import { issuedAt, newKeys, thumbprint } from "./keys.js";
import { checked, Expired, startRequest } from "./request.js";
import { type Enrollment, Unverified } from "./trust.js";

export interface Link {
  keys: BrowserKeys;
  grant: WebAuthnAuthenticationVerifyResponse;
  enrollment: Enrollment;
}

export interface Registration {
  platform: string;
  version: string;
}

export interface Comparison {
  name: string;
  digits: string;
}

export async function redeem(
  address: string,
  registration: Registration,
  show: (step: Comparison) => void,
  signal: AbortSignal,
): Promise<Link> {
  const { pairingId, secret } = parseLink(address);
  const keys = await newKeys();
  const proposal: Omit<DeviceLinkRedeemRequest, "mac"> = {
    pairingId,
    recipient: { kind: "device", deviceId: keys.deviceId },
    ...details(keys, registration),
  };
  const auth = await crypto.subtle.importKey(
    "raw",
    secret,
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const bytes = await crypto.subtle.sign("HMAC", auth, macInput(proposal, await thumbprint(keys)));
  const response = await startRequest(
    "device.link.redeem",
    { ...proposal, mac: base64(new Uint8Array(bytes)) },
    signal,
    keys,
  );
  const answer = await checked(response, validateDeviceLinkRedeemResponse);
  const digits = await comparisonDigits(
    secret,
    answer.linkingKey,
    keys.identityKey,
    answer.machineKeys,
  );
  signal.throwIfAborted();
  show({ name: answer.linkingName, digits });
  const deadline = AbortSignal.timeout(LINK_LIFETIME_SECONDS * 1000);
  const active = AbortSignal.any([deadline, signal]);
  while (!deadline.aborted) {
    const claim = await startRequest("device.link.claim", { pairingId }, active, keys);
    const result = await checked(claim, validateDeviceLinkClaimResponse);
    if (result.state === "waiting") continue;
    const { statement, grant } = result;
    if (
      statement.kind !== "device.linked" ||
      statement.deviceId !== keys.deviceId ||
      statement.name !== proposal.name ||
      statement.platform !== proposal.platform
    )
      throw new Unverified();
    return { keys, grant, enrollment: { type: "code", comparison: answer, statement } };
  }
  throw new Expired();
}

export async function byPasskey(registration: Registration, signal: AbortSignal): Promise<Link> {
  const keys = await newKeys();
  const { kind, appVersion, ...identity } = details(keys, registration);
  const body = {
    ...identity,
    deviceId: keys.deviceId,
    issuedAt: issuedAt(),
  };
  const link = { ...body, kind, appVersion, proofKeyThumbprint: await thumbprint(keys) };
  const issued = await checked(
    await startRequest("webauthn.authenticationOptions.issue", { link }, signal),
    validateWebAuthnAuthenticationOptionsIssueResponse,
  );
  const { origin, transactionId, options, challengeNonce, previousHash } = issued;
  if (
    origin !== location.origin ||
    options.rpId !== location.hostname ||
    !challengeNonce ||
    !previousHash
  )
    throw new Unverified();
  const hash = await digest(canonical({ kind: "device.linked", previousHash, ...body }));
  if (options.challenge !== (await challenge(challengeNonce, hash))) throw new Unverified();
  const credential = await navigator.credentials.get({
    publicKey: PublicKeyCredential.parseRequestOptionsFromJSON(options),
    signal,
  });
  if (!(credential instanceof PublicKeyCredential)) throw new Unverified();
  const response = credential.toJSON();
  if (!validateAuthenticationResponse(response)) throw new Unverified();
  const grant = await checked(
    await startRequest("webauthn.authentication.verify", { transactionId, response }, signal, keys),
    validateWebAuthnAuthenticationVerifyResponse,
  );
  return {
    keys,
    grant,
    enrollment: {
      type: "passkey",
      hash: hex(hash),
      credentialId: response.id,
      signature: response.response.signature,
    },
  };
}

/** Cover exactly the submitted fields and the proof key that will take the grant. */
export function macInput(
  proposal: Omit<DeviceLinkRedeemRequest, "mac">,
  proofKeyThumbprint: string,
): Uint8Array<ArrayBuffer> {
  return canonical({ proposal, proofKeyThumbprint });
}

/** Both devices compare the same keys in the same byte order. */
export async function comparisonDigits(
  secret: Uint8Array<ArrayBuffer>,
  linking: IdentityPublicKey,
  recipient: IdentityPublicKey,
  machines: readonly TrustedMachineKey[],
): Promise<string> {
  const input = await crypto.subtle.importKey("raw", secret, "HKDF", false, ["deriveBits"]);
  const machineKeys = machines
    .map((entry) => decoded(entry.identityKey.publicKey))
    .sort((a, b) => {
      for (const [i, byte] of a.entries()) {
        const difference = byte - (b[i] ?? 0);
        if (difference !== 0) return difference;
      }
      return 0;
    })
    .map(urlText);
  const info = canonical({
    linkingKey: urlText(decoded(linking.publicKey)),
    newKey: urlText(decoded(recipient.publicKey)),
    machineKeys,
  });
  const result = await crypto.subtle.deriveBits(
    { name: "HKDF", hash: "SHA-256", salt: new Uint8Array(), info },
    input,
    32,
  );
  return comparison(new Uint8Array(result));
}

function parseLink(address: string) {
  const url = new URL(address);
  const match = /^#\/link\/([\w-]+)\/([\w-]+)$/u.exec(url.hash);
  const pairingId = match?.[1];
  if (
    url.origin !== location.origin ||
    url.pathname !== "/" ||
    url.username ||
    url.password ||
    url.search ||
    !pairingId ||
    pairingId.length > PAIRING_ID_MAX_LEN ||
    !match?.[2]
  )
    throw new Unverified();
  const secret = decoded(match[2], true);
  if (secret.length !== 32) throw new Unverified();
  return { pairingId, secret };
}

function details(keys: BrowserKeys, registration: Registration) {
  return {
    kind: "web" as const,
    identityKey: keys.identityKey,
    channelKey: keys.channelKey,
    name: registration.platform,
    platform: registration.platform,
    appVersion: registration.version,
  };
}
