// Walk the issuer's append-only account history from its signed opening. The
// current installation pins its own enrollment and then the last accepted head.
import type { AccountPasskeyListResponse } from "@ai-sidekicks/contracts/account/sign-in";
import type {
  DeviceLinkRedeemResponse,
  DeviceListSnapshot,
  TrustedMachineKey,
} from "@ai-sidekicks/contracts/device";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import type {
  DeviceId,
  DeviceLinkedStatement,
  DeviceRevokedStatement,
  IdentityPublicKey,
  MachineAddedStatement,
  PasskeyPublicKey,
  AccountPasskeyAddedStatement,
  TrustStatement,
  TrustStatementSignature,
} from "@ai-sidekicks/contracts/trust-statement";
import { verifyAssertion } from "@ai-sidekicks/worker/passkey";
import { ed25519 } from "@noble/curves/ed25519.js";

import { base64, canonical, challenge, decoded, digest, hex, utf8 } from "../encoding.js";
import type { BrowserKeys } from "#renderer/store/persistence/web-account.js";
import { SignedOut } from "./request.js";

export type Enrollment =
  | { type: "code"; comparison: DeviceLinkRedeemResponse; statement: DeviceLinkedStatement }
  | { type: "passkey"; hash: string; credentialId: string; signature: string };

/** Signed removals that this installation can forward immediately after acceptance. */
export type Revocation = Extract<
  TrustStatement,
  { kind: "device.revoked" | "machine.removed" | "account.passkey.removed" }
>;

export class Unverified extends Error {}

/** The sole statement a live channel may send while this sign-in ends. */
export class SelfRevoked extends SignedOut {
  constructor(readonly statement: DeviceRevokedStatement) {
    super(true);
  }
}

export class Trust {
  readonly machines: Map<MachineId, MachineAddedStatement>;
  readonly devices: Map<DeviceId, DeviceLinkedStatement>;
  readonly passkeys: Map<
    string,
    { statement: AccountPasskeyAddedStatement; addition: string; deviceKeys: string[] }
  >;
  readonly #revoked: Map<string, string>;
  readonly replacements: Map<MachineId, string>;
  readonly #seen: Set<string>;
  readonly #positions: Map<string, number>;
  readonly #statements: TrustStatement[];
  head: string | null;
  #linked: boolean;

  constructor(prior?: Trust) {
    this.machines = new Map(prior?.machines);
    this.replacements = new Map(prior?.replacements);
    this.devices = new Map(prior?.devices);
    this.passkeys = new Map(prior?.passkeys);
    this.#revoked = new Map(prior ? prior.#revoked : []);
    this.#seen = new Set(prior ? prior.#seen : []);
    this.#positions = new Map(prior ? prior.#positions : []);
    this.#statements = prior ? [...prior.#statements] : [];
    this.head = prior?.head ?? null;
    this.#linked = prior ? prior.#linked : false;
  }

  contains(head: string): boolean {
    return this.#positions.has(head);
  }

  /** The issuer may have delivered this exact commit before the POST finished. */
  includes(statement: Revocation): boolean {
    const index = this.#positions.get(statement.previousHash);
    const recorded = index === undefined ? undefined : this.#statements[index];
    return recorded !== undefined && hex(canonical(recorded)) === hex(canonical(statement));
  }

  after(head: string | null): readonly TrustStatement[] | undefined {
    const start = head === null ? 0 : this.#positions.get(head);
    return start === undefined ? undefined : structuredClone(this.#statements.slice(start));
  }

  /** Check the single final statement against this already pinned history.
   * The live account never adopts the resulting revoked identity. */
  async selfRevocation(statement: DeviceRevokedStatement, keys: BrowserKeys): Promise<SelfRevoked> {
    try {
      await this.extend([statement], keys, statement.previousHash);
    } catch (error) {
      if (error instanceof SelfRevoked) return error;
    }
    throw new Unverified();
  }

  // Never publish a prefix of a rejected update. Verify the whole continuation,
  // including statements that landed after the stream's snapshot.
  async extend(
    statements: TrustStatement[],
    keys: BrowserKeys,
    pinned: string,
    enrollment?: Enrollment,
  ): Promise<Trust> {
    const next = new Trust(this);
    for (const statement of statements) {
      await next.#append(statement, keys, enrollment);
    }
    if (!next.#linked || (pinned && !next.contains(pinned))) throw new Unverified();
    const own = next.devices.get(keys.deviceId);
    if (
      !own ||
      !sameKey(keys.identityKey, own.identityKey) ||
      keys.channelKey.publicKey !== own.channelKey.publicKey
    ) {
      const revoked = next.#revoked.has(keys.identityKey.publicKey);
      // Only a removal signed by this active installation, directly extending
      // its verified head. An issuer update can arrive before the POST reply.
      const [first] = statements;
      if (
        revoked &&
        first?.kind === "device.revoked" &&
        first.deviceId === keys.deviceId &&
        first.signatures.length === 1 &&
        first.signatures[0].signer === "device" &&
        first.signatures[0].deviceId === keys.deviceId
      )
        throw new SelfRevoked(first);
      throw new SignedOut(revoked);
    }
    return next;
  }

  passkeyList(): AccountPasskeyListResponse {
    if (!this.head) throw new Unverified();
    return {
      head: this.head,
      passkeys: Array.from(this.passkeys.values(), ({ statement, addition, deviceKeys }) => {
        const revokedDevice = deviceKeys
          .map((key) => this.#revoked.get(key))
          .find((name) => name !== undefined);
        return {
          addition,
          platform: statement.platform,
          addedAt: statement.issuedAt,
          ...(revokedDevice ? { revokedDevice } : {}),
        };
      }),
    };
  }

  checkMachines(keys: readonly TrustedMachineKey[]): void {
    const ids = new Set(this.machines.keys());
    for (const { machineId, identityKey } of keys)
      requireMatch(
        ids.delete(machineId) &&
          this.machines.get(machineId)?.identityKey.publicKey === identityKey.publicKey,
      );
    requireMatch(ids.size === 0);
  }

  checkList(list: DeviceListSnapshot): void {
    requireMatch(this.head === list.statementHead);
    requireMatch(
      this.machines.size === list.machines.length && this.passkeys.size === list.passkeys.length,
    );
    const machines = new Set(this.machines.keys());
    for (const machine of list.machines) {
      requireMatch(
        machines.delete(machine.machineId) &&
          machine.name === this.machines.get(machine.machineId)?.name,
      );
    }
    const credentials = new Set(this.passkeys.keys());
    for (const row of list.passkeys) requireMatch(credentials.delete(row.passkeyId));
    const devices = new Set(this.devices.keys());
    for (const row of list.devices) {
      if (row.revokedAt === null)
        requireMatch(
          devices.delete(row.deviceId) && row.name === this.devices.get(row.deviceId)?.name,
        );
      else requireMatch(!this.devices.has(row.deviceId));
    }
    requireMatch(devices.size === 0);
  }

  async #append(
    statement: TrustStatement,
    keys: BrowserKeys,
    enrollment?: Enrollment,
  ): Promise<void> {
    const { signatures, ...unsigned } = statement;
    requireMatch(unsigned.previousHash === this.head && signatures.length > 0);
    const bytes = canonical(unsigned);
    const hash = await digest(bytes);
    const head = hex(hash);
    const signers: IdentityPublicKey[] = [];
    for (const signature of signatures) {
      if (this.head === null) {
        if (
          statement.kind !== "machine.added" ||
          signature.signer !== "machine" ||
          signature.machineId !== statement.machineId
        )
          throw new Unverified();
        await verifyKey(statement.identityKey, signature.signature, bytes);
      } else if (signature.signer === "passkey") {
        await verifyPasskey(
          this.passkeys.get(signature.passkeyId)?.statement.publicKey,
          signature,
          hash,
        );
      } else {
        const key =
          signature.signer === "machine"
            ? this.machines.get(signature.machineId)?.identityKey
            : this.devices.get(signature.deviceId)?.identityKey;
        if (!key) throw new Unverified();
        await verifyKey(key, signature.signature, bytes);
        signers.push(key);
      }
    }
    switch (statement.kind) {
      case "machine.added":
        requireMatch(!this.machines.has(statement.machineId) || signers.length === 0);
        if (this.#linked && this.machines.has(statement.machineId))
          this.replacements.set(statement.machineId, head);
        else this.replacements.delete(statement.machineId);
        this.#add(statement.identityKey.publicKey);
        this.#add(statement.channelKey.publicKey);
        this.machines.set(statement.machineId, statement);
        break;
      case "device.linked":
        requireMatch(!this.devices.has(statement.deviceId));
        this.#add(statement.identityKey.publicKey);
        this.#add(statement.channelKey.publicKey);
        if (
          statement.deviceId === keys.deviceId &&
          sameKey(statement.identityKey, keys.identityKey) &&
          statement.channelKey.publicKey === keys.channelKey.publicKey
        ) {
          if (enrollment?.type === "code") {
            const { comparison } = enrollment;
            requireMatch(hex(canonical(enrollment.statement)) === hex(canonical(statement)));
            requireMatch(
              signers.length === 1 && signers.some((key) => sameKey(key, comparison.linkingKey)),
            );
            this.checkMachines(comparison.machineKeys);
          } else if (enrollment?.type === "passkey") {
            const [signature] = signatures;
            requireMatch(
              head === enrollment.hash &&
                signatures.length === 1 &&
                signature.signer === "passkey" &&
                signature.passkeyId === enrollment.credentialId &&
                signature.signature === enrollment.signature,
            );
          }
          this.#linked = true;
        }
        this.devices.set(statement.deviceId, statement);
        break;
      case "device.renamed": {
        const device = this.devices.get(statement.deviceId);
        if (!device) throw new Unverified();
        this.devices.set(statement.deviceId, { ...device, name: statement.name });
        break;
      }
      case "machine.renamed": {
        const machine = this.machines.get(statement.machineId);
        if (!machine) throw new Unverified();
        this.machines.set(statement.machineId, { ...machine, name: statement.name });
        break;
      }
      case "account.passkey.added":
        requireMatch(!this.passkeys.has(statement.passkeyId));
        this.#add(base64(utf8(statement.publicKey.coseKey)));
        this.passkeys.set(statement.passkeyId, {
          statement,
          addition: head,
          deviceKeys: signatures.flatMap((signature) => {
            if (signature.signer !== "device") return [];
            const signer = this.devices.get(signature.deviceId);
            return signer ? [signer.identityKey.publicKey] : [];
          }),
        });
        break;
      case "device.revoked": {
        const device = this.devices.get(statement.deviceId);
        if (!device) throw new Unverified();
        this.#revoked.set(device.identityKey.publicKey, device.name);
        this.devices.delete(statement.deviceId);
        break;
      }
      case "machine.removed":
        this.replacements.delete(statement.machineId);
        requireMatch(this.machines.delete(statement.machineId));
        break;
      case "account.passkey.removed":
        requireMatch(this.passkeys.delete(statement.passkeyId));
        break;
    }
    this.head = head;
    this.#positions.set(head, this.#statements.push(statement));
  }

  #add(key: string): void {
    decoded(key);
    requireMatch(!this.#seen.has(key));
    this.#seen.add(key);
  }
}

function sameKey(left: IdentityPublicKey, right: IdentityPublicKey): boolean {
  return left.algorithm === right.algorithm && left.publicKey === right.publicKey;
}

function requireMatch(ok: boolean): void {
  if (!ok) throw new Unverified();
}

async function verifyKey(
  key: IdentityPublicKey,
  signature: string,
  bytes: Uint8Array<ArrayBuffer>,
): Promise<void> {
  const raw = decoded(key.publicKey);
  const signed = decoded(signature);
  if (key.algorithm === "ed25519") {
    requireMatch(
      !ed25519.Point.fromBytes(raw).isSmallOrder() &&
        ed25519.verify(signed, bytes, raw, { zip215: false }),
    );
  } else {
    const imported = await crypto.subtle.importKey(
      "raw",
      raw,
      { name: "ECDSA", namedCurve: "P-256" },
      false,
      ["verify"],
    );
    requireMatch(
      await crypto.subtle.verify({ name: "ECDSA", hash: "SHA-256" }, imported, signed, bytes),
    );
  }
}

async function verifyPasskey(
  key: PasskeyPublicKey | undefined,
  signature: Extract<TrustStatementSignature, { signer: "passkey" }>,
  hash: Uint8Array<ArrayBuffer>,
): Promise<void> {
  if (!key) throw new Unverified();
  const id = signature.passkeyId;
  const result: unknown = JSON.parse(
    await verifyAssertion(
      JSON.stringify({
        response: {
          id,
          rawId: id,
          type: "public-key",
          clientExtensionResults: {},
          response: {
            clientDataJSON: signature.clientDataJson,
            authenticatorData: signature.authenticatorData,
            signature: signature.signature,
          },
        },
        expectedChallenge: await challenge(signature.challengeNonce, hash),
        expectedOrigin: [location.origin],
        expectedRPID: location.hostname,
        credential: { id, publicKey: key.coseKey, counter: 0 },
        requireUserVerification: true,
      }),
    ),
  );
  requireMatch(
    typeof result === "object" &&
      result !== null &&
      "verified" in result &&
      result.verified === true,
  );
}
