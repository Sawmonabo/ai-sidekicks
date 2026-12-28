import {
  validateDeviceId,
  type TrustStatement,
  type TrustStatementSignature,
} from "@ai-sidekicks/contracts/trust-statement";

import type { BrowserKeys } from "#renderer/store/persistence/web-account.js";
import { RealClock } from "#renderer/lib/clock.js";
import { base64, canonical, digest, urlText, utf8 } from "../encoding.js";

/** The browser signs the exact variant it received, before sending the statement. */
export type SignStatement = <T extends UnsignedStatement>(
  statement: T,
) => Promise<T & { signatures: [TrustStatementSignature] }>;

/** A proposed account change before the device adds its signature. */
export type UnsignedStatement = WithoutSignatures<TrustStatement>;

export async function newKeys(): Promise<BrowserKeys> {
  const deviceId = crypto.randomUUID();
  if (!validateDeviceId(deviceId)) throw new Error("Cannot make a device identifier");
  const sign = { name: "ECDSA", namedCurve: "P-256" };
  const [proof, identity, channel] = await Promise.all([
    crypto.subtle.generateKey(sign, false, ["sign", "verify"]),
    crypto.subtle.generateKey(sign, false, ["sign", "verify"]),
    crypto.subtle.generateKey("X25519", false, ["deriveBits"]),
  ]);
  const { x, y } = await crypto.subtle.exportKey("jwk", proof.publicKey);
  if (!x || !y) throw new Error("Missing device key");
  return {
    deviceId,
    proof: proof.privateKey,
    identity: identity.privateKey,
    channel: channel.privateKey,
    jwk: { kty: "EC", crv: "P-256", x, y },
    identityKey: { algorithm: "p256", publicKey: await exported(identity.publicKey) },
    channelKey: { algorithm: "x25519", publicKey: await exported(channel.publicKey) },
  };
}

export async function thumbprint(keys: BrowserKeys): Promise<string> {
  return urlText(await digest(canonical(keys.jwk)));
}

export async function sign(
  key: CryptoKey,
  bytes: Uint8Array<ArrayBuffer>,
): Promise<Uint8Array<ArrayBuffer>> {
  return new Uint8Array(await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, key, bytes));
}

/** Bind a fresh proof to this request. Token endpoints use no access-token hash. */
export async function proof(keys: BrowserKeys, htu: string, token?: string): Promise<string> {
  const header = { typ: "dpop+jwt", alg: "ES256", jwk: keys.jwk };
  const claims = {
    htu,
    htm: "POST",
    iat: Math.floor(new RealClock().now() / 1000),
    jti: crypto.randomUUID(),
    ...(token ? { ath: urlText(await digest(utf8(token))) } : {}),
  };
  const input = urlText(canonical(header)) + "." + urlText(canonical(claims));
  return input + "." + urlText(await sign(keys.proof, utf8(input)));
}

export function issuedAt(): string {
  const nowMs = new RealClock().now();
  return new Date(nowMs).toISOString();
}

async function exported(key: CryptoKey): Promise<string> {
  return base64(new Uint8Array(await crypto.subtle.exportKey("raw", key)));
}

type WithoutSignatures<T> = T extends TrustStatement ? Omit<T, "signatures"> : never;
