import type { ChannelProfile } from "@ai-sidekicks/contracts/channel";
import type { RELAY_CHANNEL_REFUSALS } from "@ai-sidekicks/contracts/relay/negotiation";
import { chacha20poly1305 } from "@noble/ciphers/chacha.js";

/** Owned message bytes suitable for WebCrypto and transferable between hosts. */
export type Bytes = Uint8Array<ArrayBuffer>;

/** A carrier closes on every failure. Only these two wire refusals can cross it. */
export class ChannelError extends Error {
  readonly refusal: (typeof RELAY_CHANNEL_REFUSALS)[number] | undefined;

  constructor(refusal?: ChannelError["refusal"]) {
    super("Channel closed");
    this.refusal = refusal;
  }
}

type Direction = "encrypt" | "decrypt";

/** A single Noise CipherState. Each key has exactly one direction and one nonce owner. */
export class Cipher {
  #key: CryptoKey | Bytes | undefined;
  readonly #direction: Direction;
  #counter = 0n;

  private constructor(key: CryptoKey | Bytes, direction: Direction) {
    this.#key = key;
    this.#direction = direction;
  }

  /** Takes ownership of the key, retaining its bytes only for ChaChaPoly. */
  static async create(profile: ChannelProfile, key: Bytes, direction: Direction): Promise<Cipher> {
    switch (profile) {
      case "Noise_KK_25519_AESGCM_SHA256":
        try {
          const imported = await crypto.subtle.importKey("raw", key, "AES-GCM", false, [direction]);
          return new Cipher(imported, direction);
        } finally {
          key.fill(0);
        }
      case "Noise_KK_25519_ChaChaPoly_SHA256":
        return new Cipher(key, direction);
    }
  }

  async apply(message: Bytes, additionalData: Bytes = new Uint8Array()): Promise<Bytes> {
    const key = this.#key;
    if (!key || this.#counter === (1n << 64n) - 1n) throw new ChannelError();
    // Noise uses little-endian counters for ChaChaPoly and big-endian counters for AESGCM.
    const iv = new Uint8Array(12);
    new DataView(iv.buffer).setBigUint64(4, this.#counter++, key instanceof Uint8Array);
    const direction = this.#direction;
    try {
      if (key instanceof Uint8Array) {
        const cipher = chacha20poly1305(key, iv, additionalData);
        return new Uint8Array(cipher[direction](message));
      }
      const algorithm = { name: "AES-GCM", iv, additionalData };
      return new Uint8Array(await crypto.subtle[direction](algorithm, key, message));
    } catch {
      throw new ChannelError(direction === "decrypt" ? "channel.decryptionFailed" : undefined);
    }
  }

  close(): void {
    if (this.#key instanceof Uint8Array) this.#key.fill(0);
    this.#key = undefined;
  }
}
