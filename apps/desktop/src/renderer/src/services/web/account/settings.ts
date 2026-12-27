// The same selections as the desktop. The browser signs its own choices and never
// forwards the trusted device's private material or a choice to enable a computer.
import type { AccountPasskeyListResponse } from "@ai-sidekicks/contracts/account/sign-in";
import type { ControlPlaneCallRequest } from "@ai-sidekicks/contracts/device";
import { validateMachineRemoteControlResponse } from "@ai-sidekicks/contracts/machine/registration";
import type {
  TrustStatement,
  TrustStatementSignature,
} from "@ai-sidekicks/contracts/trust-statement";
import type { ControlPlaneResult } from "#shared/daemon/method-bindings.js";
import type { DaemonReply } from "../../daemon/reply.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import type { BrowserKeys } from "#renderer/store/persistence/web-account.js";
import { base64, canonical } from "../encoding.js";
import type { Access } from "./identity.js";
import { sign, issuedAt } from "./keys.js";
import { Invitation } from "./invitation.js";
import { register } from "./passkey.js";
import { empty, Expired, Refused } from "./request.js";
import { type Revocation, type SelfRevoked, type Trust, Unverified } from "./trust.js";

export type Selection = Exclude<
  ControlPlaneCallRequest,
  { procedure: "device.statement.list" | "device.pushAddress.update" }
>;
export type SignStatement = <T extends Unsigned>(
  statement: T,
) => Promise<T & { signatures: [TrustStatementSignature] }>;

export class BrowserSettings {
  readonly #access: Access;
  readonly #current: () => Trust;
  readonly #accepted: (removal: Revocation | SelfRevoked) => Promise<void>;
  readonly #keys: BrowserKeys;
  readonly #user: () => string;
  readonly #sign: SignStatement;
  readonly #invite: Invitation;
  readonly #signal: AbortSignal;

  constructor(
    access: Access,
    keys: BrowserKeys,
    current: () => Trust,
    accepted: (removal: Revocation | SelfRevoked) => Promise<void>,
    user: () => string,
    signal: AbortSignal,
  ) {
    this.#access = access;
    this.#current = current;
    this.#accepted = accepted;
    this.#user = user;
    this.#keys = keys;
    this.#signal = signal;
    this.#sign = async <T extends Unsigned>(statement: T) => {
      checkHead(this.#current(), statement.previousHash);
      const signature = base64(await sign(keys.identity, canonical(statement)));
      checkHead(this.#current(), statement.previousHash);
      const signatures: [TrustStatementSignature] = [
        { signer: "device", deviceId: keys.deviceId, signature },
      ];
      return { ...statement, signatures };
    };
    this.#invite = new Invitation(access, keys, current, this.#sign, signal);
  }

  async reply<T>(change: () => Promise<T>): Promise<DaemonReply<T>> {
    try {
      return { status: "served", value: await change() };
    } catch (error) {
      const code =
        error instanceof Expired
          ? "device.link.expired"
          : error instanceof Unverified
            ? "device.statement.refused"
            : error instanceof Refused && error.status === 429
              ? "relay.rateLimited"
              : "call-rejected";
      return {
        status: "refused",
        refusal: refuse("devices", code, "The account could not confirm this change."),
      };
    }
  }

  call<M extends Selection["procedure"]>(
    choice: Selection & { procedure: M },
  ): Promise<ControlPlaneResult<M>>;
  async call(choice: Selection): Promise<ControlPlaneResult<Selection["procedure"]>> {
    switch (choice.procedure) {
      case "device.link.start":
        return this.#invite.start();
      case "device.link.read":
        return this.#invite.read(choice.input.pairingId);
      case "device.link.confirm":
        return this.#invite.confirm(choice.input);
      case "device.link.cancel":
        return this.#invite.cancel(choice.input.pairingId);
    }
    const previousHash = choice.input.statementHead;
    const trust = this.#current();
    checkHead(trust, previousHash);
    const time = { previousHash, issuedAt: issuedAt() };
    switch (choice.procedure) {
      case "machine.remoteControl.update": {
        const { machineId } = choice.input;
        return this.#access.call(
          choice.procedure,
          { machineId, enabled: false, expectedHead: previousHash },
          validateMachineRemoteControlResponse,
        );
      }
      case "machine.rename": {
        const { machineId, name } = choice.input;
        const statement = await this.#sign({ ...time, kind: "machine.renamed", machineId, name });
        return this.#access.call(choice.procedure, { statement }, empty);
      }
      case "machine.remove": {
        const statement = await this.#sign({
          ...time,
          kind: "machine.removed",
          machineId: choice.input.machineId,
        });
        const result = await this.#access.call(choice.procedure, { statement }, empty);
        await this.#accepted(statement);
        return result;
      }
      case "device.rename": {
        const { deviceId, name } = choice.input;
        const statement = await this.#sign({ ...time, kind: "device.renamed", deviceId, name });
        return this.#access.call(choice.procedure, { statement }, empty);
      }
      case "device.revoke": {
        const statement = await this.#sign({
          ...time,
          kind: "device.revoked",
          deviceId: choice.input.deviceId,
        });
        // Prepare the last write before the issuer withdraws this sign-in.
        const removal =
          statement.deviceId === this.#keys.deviceId
            ? await trust.selfRevocation([statement], this.#keys)
            : statement;
        const result = await this.#access.call(choice.procedure, { statement }, empty);
        await this.#accepted(removal);
        return result;
      }
      case "device.forget":
        return this.#access.call(choice.procedure, choice.input, empty);
    }
  }

  passkeys(): AccountPasskeyListResponse | undefined {
    try {
      return this.#current().passkeyList();
    } catch (error) {
      if (error instanceof Unverified) return undefined;
      throw error;
    }
  }

  async addPasskey(): Promise<void> {
    const trust = this.#current();
    const previousHash = trust.head;
    const browser = trust.devices.get(this.#keys.deviceId);
    if (!previousHash || !browser) throw new Unverified();
    const { transactionId, verified } = await register(this.#access, this.#user(), this.#signal);
    const { passkeyId, publicKey, providerName } = verified;
    const statement = await this.#sign({
      kind: "account.passkey.added",
      passkeyId,
      publicKey,
      platform: providerName ?? browser.platform,
      issuedAt: issuedAt(),
      previousHash,
    });
    await this.#access.call("webauthn.credential.activate", { transactionId, statement }, empty);
  }

  async removePasskey(head: string, addition: string): Promise<void> {
    const trust = this.#current();
    checkHead(trust, head);
    const key = Array.from(trust.passkeys.values()).find((entry) => entry.addition === addition);
    if (!key) throw new Unverified();
    const statement = await this.#sign({
      kind: "account.passkey.removed",
      passkeyId: key.statement.passkeyId,
      issuedAt: issuedAt(),
      previousHash: head,
    });
    await this.#access.call("webauthn.credential.revoke", { statement }, empty);
    await this.#accepted(statement);
  }
}

type WithoutSignatures<T> = T extends TrustStatement ? Omit<T, "signatures"> : never;
type Unsigned = WithoutSignatures<TrustStatement>;

function checkHead(trust: Trust, expected: string | null): void {
  if (!expected || trust.head !== expected) throw new Unverified();
}
