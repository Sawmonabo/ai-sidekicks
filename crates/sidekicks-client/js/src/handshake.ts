// Noise revision 34, KK initiator. Both static public keys come from the verified chain.
// The only handshake payload in either direction is empty.
import {
  CHANNEL_HANDSHAKE,
  CHANNEL_REKEY,
  CHANNEL_TAG_BYTES,
  type ChannelProfile,
} from "@ai-sidekicks/contracts/channel";
import type {
  ChannelPublicKey,
  DeviceLinkedStatement,
  MachineAddedStatement,
} from "@ai-sidekicks/contracts/trust-statement";

import { ChannelError, Cipher, type Bytes } from "./cipher.js";

const KEY_BYTES = 32;
const EMPTY = new Uint8Array();
type Kind = typeof CHANNEL_HANDSHAKE | typeof CHANNEL_REKEY;

/** The browser supplies its unwrapped non-extractable private key. The phone supplies only
 * the Keychain exchange, transferring the 32-byte result to the channel for erasure. */
export type DeviceKey = CryptoKey | ((publicKey: Bytes) => Promise<Bytes>);

/** The device and destination from the current verified chain. A rename keeps both pins. */
export interface ChannelLinks {
  readonly device: Pick<DeviceLinkedStatement, "deviceId" | "channelKey">;
  readonly machine: Pick<MachineAddedStatement, "machineId" | "channelKey">;
}

/** The public negotiation and pinned key exchanges reused for this carrier only. */
export interface Binding {
  readonly profile: ChannelProfile;
  readonly prologue: Bytes;
  readonly key: DeviceKey;
  readonly authorize: () => void;
  readonly device: Bytes;
  readonly machine: Bytes;
}

/** Each direction starts with a fresh independent nonce counter. */
export interface Transport {
  send: Cipher;
  receive: Cipher;
}

/** Decode the signed standard-base64 value once, before any asynchronous exchange. */
export function publicBytes(key: ChannelPublicKey): Bytes {
  if (key.algorithm !== "x25519" || key.publicKey.length !== 44 || !key.publicKey.endsWith("="))
    throw new ChannelError();
  const raw = atob(key.publicKey);
  if (raw.length !== KEY_BYTES) throw new ChannelError();
  return Uint8Array.from(raw, (character) => character.charCodeAt(0));
}

/** One ephemeral and one evolving symmetric state, discarded on failure or Split. */
export class Handshake {
  readonly #binding: Binding;
  readonly #ephemeral: CryptoKey;
  #hash: Bytes;
  #chain: Bytes;

  private constructor(binding: Binding, ephemeral: CryptoKey, initial: Bytes) {
    this.#binding = binding;
    this.#ephemeral = ephemeral;
    this.#hash = initial;
    this.#chain = initial.slice();
  }

  /** Mix the prologue and pre-messages in initiator order, then write e, es, ss. */
  static async start(
    binding: Binding,
    kind: Kind,
  ): Promise<{ pending: Handshake; message: Bytes }> {
    const ephemeral = await crypto.subtle.generateKey("X25519", false, ["deriveBits"]);
    const e = new Uint8Array(await crypto.subtle.exportKey("raw", ephemeral.publicKey));
    const name = new TextEncoder().encode(binding.profile);
    const initial = name.length > KEY_BYTES ? await hash(name) : new Uint8Array(KEY_BYTES);
    if (name.length <= KEY_BYTES) initial.set(name);
    const pending = new Handshake(binding, ephemeral.privateKey, initial);
    try {
      await pending.#mixHash(binding.prologue);
      await pending.#mixHash(binding.device);
      await pending.#mixHash(binding.machine);
      await pending.#mixHash(e);
      const tag = await pending.#payload(binding.machine, "encrypt", EMPTY);
      await pending.#mixHash(tag);
      return { pending, message: join(Uint8Array.of(kind), e, tag) };
    } catch (error) {
      pending.close();
      throw error;
    }
  }

  /** Authenticate e, ee, se and split only after the responder's empty payload verifies. */
  async finish(kind: Kind, message: Bytes): Promise<Transport> {
    try {
      if (message.length !== 1 + KEY_BYTES + CHANNEL_TAG_BYTES || message[0] !== kind)
        throw new ChannelError();
      const e = message.subarray(1, 1 + KEY_BYTES);
      const tag = message.subarray(1 + KEY_BYTES);
      await this.#mixHash(e);
      await this.#payload(e, "decrypt", tag);
      await this.#mixHash(tag);
      const [send, receive] = await hkdf(this.#chain, EMPTY);
      try {
        const outgoing = await Cipher.create(this.#binding.profile, send, "encrypt");
        return {
          send: outgoing,
          receive: await Cipher.create(this.#binding.profile, receive, "decrypt"),
        };
      } catch (error) {
        send.fill(0);
        receive.fill(0);
        throw error;
      }
    } finally {
      this.close();
    }
  }

  close(): void {
    this.#chain.fill(0);
  }

  async #mixHash(input: Bytes): Promise<void> {
    this.#hash = await hash(join(this.#hash, input));
  }

  async #payload(peer: Bytes, direction: "encrypt" | "decrypt", payload: Bytes): Promise<Bytes> {
    // Both KK messages mix the ephemeral exchange and then the static exchange.
    // There is no encrypted field between them, so the first cipher key is unused.
    const unused = await this.#mixKey(this.#ephemeral, peer);
    unused.fill(0);
    this.#binding.authorize();
    const key = await this.#mixKey(this.#binding.key, peer);
    const cipher = await Cipher.create(this.#binding.profile, key, direction);
    try {
      return await cipher.apply(payload, this.#hash);
    } finally {
      cipher.close();
    }
  }

  async #mixKey(key: DeviceKey, peer: Bytes): Promise<Bytes> {
    const secret = typeof key === "function" ? await key(peer.slice()) : await exchange(key, peer);
    try {
      // WebCrypto rejects all-zero exchanges itself. Apply the same rule to the bridge.
      if (secret.length !== KEY_BYTES || secret.reduce((bits, byte) => bits | byte, 0) === 0)
        throw new ChannelError();
      const [chain, cipherKey] = await hkdf(this.#chain, secret);
      this.#chain.fill(0);
      this.#chain = chain;
      return cipherKey;
    } finally {
      secret.fill(0);
    }
  }
}

async function exchange(privateKey: CryptoKey, peer: Bytes): Promise<Bytes> {
  if (
    privateKey.extractable ||
    privateKey.type !== "private" ||
    privateKey.algorithm.name !== "X25519"
  )
    throw new ChannelError();
  const publicKey = await crypto.subtle.importKey("raw", peer, "X25519", false, []);
  return new Uint8Array(
    await crypto.subtle.deriveBits(
      { name: "X25519", public: publicKey },
      privateKey,
      KEY_BYTES * 8,
    ),
  );
}

async function hash(bytes: Bytes): Promise<Bytes> {
  return new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
}

// HKDF with empty info. MixKey and Split both take the two SHA-256 outputs in order.
async function hkdf(salt: Bytes, input: Bytes): Promise<[Bytes, Bytes]> {
  const key = await crypto.subtle.importKey("raw", input, "HKDF", false, ["deriveBits"]);
  const output = new Uint8Array(
    await crypto.subtle.deriveBits(
      { name: "HKDF", hash: "SHA-256", salt, info: EMPTY },
      key,
      2 * KEY_BYTES * 8,
    ),
  );
  return [output.subarray(0, KEY_BYTES), output.subarray(KEY_BYTES)];
}

/** Concatenate the original wire bytes in transcript order without re-encoding them. */
export function join(...parts: Bytes[]): Bytes {
  const joined = new Uint8Array(parts.reduce((size, part) => size + part.length, 0));
  let offset = 0;
  for (const part of parts) {
    joined.set(part, offset);
    offset += part.length;
  }
  return joined;
}
