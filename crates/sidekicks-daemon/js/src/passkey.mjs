import { verifyAuthenticationResponse } from "@simplewebauthn/server";
import { isoBase64URL } from "@simplewebauthn/server/helpers";

/** Verifies a single assertion against the origin, relying party and challenge held locally. */
export async function verifyAuthentication(checkJson) {
  const check = JSON.parse(checkJson);
  check.credential.publicKey = isoBase64URL.toBuffer(check.credential.publicKey);
  const result = await verifyAuthenticationResponse(check);
  return JSON.stringify({ verified: result.verified });
}
