// Only this device sees the fragment. The hosted read returns the proposal and
// issuer-verified thumbprint. Release the secret once their MAC checks.
import {
  type ConfirmLink,
  type DeviceLinkRedeemRequest,
  type LinkComparison,
  type StartedLink,
  validateDeviceLinkPending,
  validateDeviceLinkStartResponse,
} from "@ai-sidekicks/contracts/device";
import type { EmptyPayload } from "@ai-sidekicks/contracts/method-descriptor";
import { ed25519, x25519 } from "@noble/curves/ed25519.js";

import { RealClock, type ScheduledHandle } from "#renderer/lib/clock.js";
import { parseInstant } from "#renderer/lib/instant.js";
import type { BrowserKeys } from "#renderer/store/persistence/web-account.js";
import { decoded, urlText } from "../encoding.js";
import type { Access } from "./identity.js";
import { issuedAt, type SignStatement } from "./keys.js";
import { comparisonDigits, macInput } from "./link.js";
import { empty, Expired } from "./request.js";
import { type Trust, Unverified } from "./trust.js";

export class Invitation {
  readonly #access: Access;
  readonly #keys: BrowserKeys;
  readonly #current: () => Trust;
  readonly #sign: SignStatement;
  readonly #clock = new RealClock();
  #opening: symbol | undefined;
  #link: { id: string; deadline: ScheduledHandle; phase: Phase } | undefined;

  constructor(
    access: Access,
    keys: BrowserKeys,
    current: () => Trust,
    sign: SignStatement,
    signal: AbortSignal,
  ) {
    this.#access = access;
    this.#keys = keys;
    this.#current = current;
    this.#sign = sign;
    signal.addEventListener("abort", () => this.#clear(), { once: true });
  }

  async start(): Promise<StartedLink> {
    this.#current();
    const opening = Symbol();
    this.#opening = opening;
    const { pairingId, expiresAt } = await this.#access.call(
      "device.link.start",
      {},
      validateDeviceLinkStartResponse,
    );
    if (this.#opening !== opening) {
      await this.cancel(pairingId);
      throw new Expired();
    }
    const deadline = parseInstant(expiresAt).epochMilliseconds;
    if (deadline === undefined || deadline <= this.#clock.now() || !/^[\w-]+$/u.test(pairingId))
      throw new Expired();
    const secret = crypto.getRandomValues(new Uint8Array(32));
    this.#clear();
    this.#link = {
      id: pairingId,
      deadline: this.#clock.scheduleTimeout(() => this.#clear(), deadline - this.#clock.now()),
      phase: { type: "waiting", secret },
    };
    return {
      pairingId,
      expiresAt,
      url: location.origin + "/#/link/" + pairingId + "/" + urlText(secret),
    };
  }

  async read(pairingId: string): Promise<LinkComparison> {
    const link = this.#link;
    if (!link || link.id !== pairingId) throw new Expired();
    if (link.phase.type === "ready") return link.phase.display;
    const pending = await this.#access.call(
      "device.link.read",
      { pairingId },
      validateDeviceLinkPending,
    );
    if (pending.state === "waiting") return { type: "waiting" };
    const {
      proposal: { mac, ...proposal },
      proofKeyThumbprint,
      machineKeys,
      statementHead,
    } = pending;
    const trust = this.#current();
    if (proposal.pairingId !== pairingId || trust.head !== statementHead) throw new Unverified();
    trust.checkMachines(machineKeys);
    const { secret } = link.phase;
    const key = await crypto.subtle.importKey(
      "raw",
      secret,
      { name: "HMAC", hash: "SHA-256" },
      false,
      ["verify"],
    );
    if (
      !(await crypto.subtle.verify(
        "HMAC",
        key,
        decoded(mac),
        macInput(proposal, proofKeyThumbprint),
      ))
    )
      throw new Unverified();
    const { identityKey, channelKey, recipient, kind, name, platform } = proposal;
    if (
      (kind === "desktop") !== (recipient.kind === "machine") ||
      identityKey.publicKey === channelKey.publicKey
    )
      throw new Unverified();
    if (recipient.kind === "machine") {
      // A lost claim can leave the recipient several removed peer links behind.
      const history = trust.after(null);
      if (!history || trust.machines.has(recipient.machineId)) throw new Unverified();
      const prior = proposal.previousEnrollment;
      let previous = prior?.kind === "retained" ? prior.addition : undefined;
      if (prior?.kind === "unclaimed") {
        const index = history.findIndex(
          (entry) => entry.kind === "machine.added" && entry.machineId === recipient.machineId,
        );
        const first = history[index];
        if (
          index <= 0 ||
          first?.kind !== "machine.added" ||
          first.signatures.length !== 1 ||
          first.signatures[0]?.signer === "passkey" ||
          first.identityKey.publicKey !== prior.identityKey.publicKey ||
          first.channelKey.publicKey !== prior.channelKey.publicKey
        )
          throw new Unverified();
        previous = history[index + 1]?.previousHash ?? undefined;
        if (!previous) throw new Unverified();
      }
      let removed = false;
      let found = false;
      for (let position = history.length - 1; position >= 0; position--) {
        const entry = history[position];
        if (entry?.kind === "machine.removed" && entry.machineId === recipient.machineId)
          removed = true;
        if (entry?.kind !== "machine.added" || entry.machineId !== recipient.machineId) continue;
        if (!removed || !previous) throw new Unverified();
        if (history[position + 1]?.previousHash === previous) {
          found = true;
          break;
        }
        if (entry.signatures.length !== 1 || entry.signatures[0]?.signer === "passkey")
          throw new Unverified();
        removed = false;
      }
      if (found !== (proposal.previousEnrollment !== undefined)) throw new Unverified();
    } else if (proposal.previousEnrollment !== undefined) throw new Unverified();
    const raw = decoded(identityKey.publicKey);
    if (identityKey.algorithm === "ed25519") {
      if (ed25519.Point.fromBytes(raw).isSmallOrder()) throw new Unverified();
    } else {
      if (recipient.kind === "machine") throw new Unverified();
      await crypto.subtle.importKey("raw", raw, { name: "ECDSA", namedCurve: "P-256" }, false, [
        "verify",
      ]);
    }
    // The library rejects a non-contributory channel key. Use a fixed public
    // input here, never this installation's private channel key.
    x25519.getSharedSecret(new Uint8Array(32), decoded(channelKey.publicKey));
    const digits = (
      await comparisonDigits(secret, this.#keys.identityKey, identityKey, machineKeys)
    ).replaceAll(" ", "");
    if (link !== this.#link) throw new Expired();
    const display: LinkComparison = { type: "ready", name, platform, digits };
    link.phase = { type: "ready", proposal: pending.proposal, statementHead, display };
    return display;
  }

  async cancel(pairingId: string): Promise<EmptyPayload> {
    if (this.#link?.id === pairingId) this.#clear();
    return this.#access.call("device.link.cancel", { pairingId }, empty);
  }

  async confirm({ pairingId, digits }: ConfirmLink): Promise<EmptyPayload> {
    const link = this.#link;
    if (
      !link ||
      link.id !== pairingId ||
      link.phase.type !== "ready" ||
      link.phase.display.digits !== digits
    )
      throw new Expired();
    this.#clear();
    const { proposal, statementHead } = link.phase;
    const { recipient, identityKey, name, platform, channelKey } = proposal;
    const common = { previousHash: statementHead, issuedAt: issuedAt(), name, channelKey };
    if (recipient.kind === "device") {
      const statement = await this.#sign({
        ...common,
        kind: "device.linked",
        deviceId: recipient.deviceId,
        platform,
        identityKey,
      });
      return this.#access.call("device.link.confirm", { pairingId, statement }, empty);
    }
    if (identityKey.algorithm !== "ed25519") throw new Unverified();
    const statement = await this.#sign({
      ...common,
      kind: "machine.added",
      machineId: recipient.machineId,
      identityKey,
    });
    return this.#access.call("device.link.confirm", { pairingId, statement }, empty);
  }

  #clear(): void {
    this.#opening = undefined;
    if (this.#link) this.#clock.cancel(this.#link.deadline);
    this.#link = undefined;
  }
}

type Phase =
  | { type: "waiting"; secret: Uint8Array<ArrayBuffer> }
  | {
      type: "ready";
      statementHead: string;
      proposal: DeviceLinkRedeemRequest;
      display: Extract<LinkComparison, { type: "ready" }>;
    };
