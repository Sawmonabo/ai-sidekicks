// This origin's installation only. Private keys are nonextractable CryptoKeys.
// Session data, access tokens, link URLs and pairing secrets never enter this store.
import { openDB, type DBSchema } from "idb";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import type {
  DeviceId,
  IdentityPublicKey,
  ChannelPublicKey,
} from "@ai-sidekicks/contracts/trust-statement";
import type { WebAuthnAuthenticationVerifyResponse } from "@ai-sidekicks/contracts/webauthn/ceremony";

export const DATABASE = "sidekicks-browser-account";

export interface Identity {
  keys: BrowserKeys;
  userId: WebAuthnAuthenticationVerifyResponse["userId"];
  refreshToken: string;
  head: string;
  /** Relay displacements survive closing this tab until the person takes the connection back. */
  displaced?: MachineId[];
}

export interface BrowserKeys {
  readonly deviceId: DeviceId;
  readonly identityKey: IdentityPublicKey;
  readonly channelKey: ChannelPublicKey;
  readonly identity: CryptoKey;
  readonly channel: CryptoKey;
  readonly proof: CryptoKey;
  readonly jwk: { kty: "EC"; crv: "P-256"; x: string; y: string };
}

export async function saved(): Promise<Identity | undefined> {
  const db = await database();
  try {
    return await db.get("account", "current");
  } finally {
    db.close();
  }
}

export async function save(identity: Identity | undefined): Promise<void> {
  const db = await database();
  try {
    if (identity) await db.put("account", identity, "current");
    else await db.delete("account", "current");
  } finally {
    db.close();
  }
}
interface Keyring extends DBSchema {
  account: { key: "current"; value: Identity };
}

function database() {
  return openDB<Keyring>(DATABASE, 1, {
    upgrade(db) {
      db.createObjectStore("account");
    },
  });
}
