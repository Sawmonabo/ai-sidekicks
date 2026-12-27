// The browser has already opened the Web Push envelope. Only its contents
// travel here. The worker cannot read a device's channel or account key.
import { Aes256Gcm, CipherSuite, HkdfSha256 } from "@hpke/core";
import { XWing } from "@hpke/hybridkem-x-wing";
import {
  PUSH_INFO,
  PUSH_ENCAPSULATED_KEY_BYTES,
  validatePushNotice,
  type PushNotice,
} from "@ai-sidekicks/contracts/attention";
import { PUSH_SEALED_NOTICE_MAX_BYTES } from "@ai-sidekicks/contracts/push";
import type { PushRecipient } from "#renderer/store/persistence/web-notifications.js";
import { base64, utf8 } from "../encoding.js";

export type VisibleNotice = Extract<PushNotice, { type: "show" }>;

/** The X-Wing implementation supplies a serialized private key. Seal it once
 * under a non-extractable, device-local WebCrypto key before persistence. */
export async function newRecipient(): Promise<PushRecipient> {
  const kem = new XWing();
  const pair = await kem.generateKeyPair();
  const wrappingKey = await crypto.subtle.generateKey({ name: "AES-GCM", length: 256 }, false, [
    "encrypt",
    "decrypt",
  ]);
  const nonce = crypto.getRandomValues(new Uint8Array(12));
  const secret = await kem.serializePrivateKey(pair.privateKey);
  try {
    return {
      publicKey: base64(new Uint8Array(await kem.serializePublicKey(pair.publicKey))),
      wrappingKey,
      nonce,
      encrypted: await crypto.subtle.encrypt({ name: "AES-GCM", iv: nonce }, wrappingKey, secret),
    };
  } finally {
    new Uint8Array(secret).fill(0);
  }
}

export async function openNotice(
  recipient: PushRecipient,
  data: ArrayBuffer,
): Promise<VisibleNotice> {
  if (
    data.byteLength <= PUSH_ENCAPSULATED_KEY_BYTES ||
    data.byteLength > PUSH_SEALED_NOTICE_MAX_BYTES
  )
    throw new Error("Invalid push size");
  const suite = new CipherSuite({ kem: new XWing(), kdf: new HkdfSha256(), aead: new Aes256Gcm() });
  const secret = await crypto.subtle.decrypt(
    { name: "AES-GCM", iv: recipient.nonce },
    recipient.wrappingKey,
    recipient.encrypted,
  );
  try {
    const bytes = await suite.open(
      {
        recipientKey: await suite.kem.deserializePrivateKey(secret),
        enc: data.slice(0, PUSH_ENCAPSULATED_KEY_BYTES),
        info: utf8(PUSH_INFO),
      },
      data.slice(PUSH_ENCAPSULATED_KEY_BYTES),
    );
    const notice: unknown = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes));
    if (!validatePushNotice(notice) || notice.type !== "show")
      throw new Error("Invalid web notification");
    return notice;
  } finally {
    new Uint8Array(secret).fill(0);
  }
}
