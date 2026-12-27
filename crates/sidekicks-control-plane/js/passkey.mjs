// The Worker returns JSON through wasm-bindgen. Its logs omit exception text because the
// library can include the assertion or challenge in a refusal.
import { ed25519 } from "@noble/curves/ed25519.js";
import { verifyAuthenticationResponse, verifyRegistrationResponse } from "@simplewebauthn/server";
import { cose, decodeCredentialPublicKey, isoBase64URL } from "@simplewebauthn/server/helpers";

// The machines' verifier imports RSA keys of at most this many modulus bits.
const RSA_MODULUS_BITS_MAX = 8192;

const REFUSED = JSON.stringify({ verified: false });

function refuseThrown(leg) {
  globalThis.console?.error(`passkey ${leg} check threw`);
  return REFUSED;
}

function countBits(bytes) {
  const first = bytes.findIndex((byte) => byte !== 0);
  return first < 0 ? 0 : (bytes.length - first) * 8 - (Math.clz32(bytes[first]) - 24);
}

// Whether a verified passkey's key is one the machines' verifier refuses: an RSA modulus over
// 8,192 bits, or an Ed25519 point that is small-order; a point that is not canonical throws in
// `fromBytes`, which refuses it too.
function isRefusedKey(coseKey) {
  const algorithm = coseKey.get(cose.COSEKEYS.alg);
  if (algorithm === cose.COSEALG.RS256) {
    return countBits(coseKey.get(cose.COSEKEYS.n)) > RSA_MODULUS_BITS_MAX;
  }
  if (algorithm === cose.COSEALG.EdDSA) {
    return ed25519.Point.fromBytes(coseKey.get(cose.COSEKEYS.x)).isSmallOrder();
  }
  return false;
}

/** Checks the attestation and returns a credential the machine can verify, or a refusal. */
export async function verifyRegistration(checkJson) {
  try {
    const result = await verifyRegistrationResponse(JSON.parse(checkJson));
    if (!result.verified) return REFUSED;
    const info = result.registrationInfo;
    const coseKey = decodeCredentialPublicKey(info.credential.publicKey);
    if (isRefusedKey(coseKey)) return REFUSED;
    return JSON.stringify({
      verified: true,
      credentialId: info.credential.id,
      publicKey: {
        coseAlgorithm: coseKey.get(cose.COSEKEYS.alg),
        coseKey: isoBase64URL.fromBuffer(info.credential.publicKey),
      },
      aaguid: info.aaguid,
      counter: info.credential.counter,
    });
  } catch {
    return refuseThrown("registration");
  }
}

/** Checks the same assertion in the Worker and the daemon. A rejected promise carries no verdict. */
export async function verifyAssertion(checkJson) {
  const check = JSON.parse(checkJson);
  check.credential.publicKey = isoBase64URL.toBuffer(check.credential.publicKey);
  const result = await verifyAuthenticationResponse(check);
  if (result.verified !== true) return REFUSED;
  return JSON.stringify({ verified: true, newCounter: result.authenticationInfo.newCounter });
}

/** Converts library exceptions to refusals for the Worker's authentication route. */
export async function verifyAuthentication(checkJson) {
  try {
    return await verifyAssertion(checkJson);
  } catch {
    return refuseThrown("authentication");
  }
}
