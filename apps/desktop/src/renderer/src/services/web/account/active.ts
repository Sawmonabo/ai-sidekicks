import { RelayError } from "@ai-sidekicks/channel/relay/websocket";
import type { ChannelLinks } from "@ai-sidekicks/channel";
import {
  type DeviceListSnapshot,
  type DevicePushAddressUpdateRequest,
  validateDeviceStatementListResponse,
} from "@ai-sidekicks/contracts/device";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import { validateDevicePushKeyReadResponse } from "@ai-sidekicks/contracts/push";
import { validateRelayNegotiationResponse } from "@ai-sidekicks/contracts/relay/negotiation";
import type { TrustStatement } from "@ai-sidekicks/contracts/trust-statement";

import { issuedAt } from "./keys.js";
import { BrowserSettings } from "./settings.js";
import type { WebAccount } from "../account.js";
import { follow } from "./feed.js";
import type { Identity } from "#renderer/store/persistence/web-account.js";
import { Access, forget, remember, watchIdentity } from "./identity.js";
import type { Link } from "./link.js";
import { empty, Refused, SignedOut } from "./request.js";
import { ClosingRevocation, type Revocation, SelfRevoked, Trust, Unverified } from "./trust.js";

export interface SessionEvents {
  ready(account: WebAccount): void;
  ended(result: { failed: boolean; revoked: boolean }): void;
  failed(unverified: boolean): void;
}

export function connect(
  start: Identity | Link,
  lifetime: AbortSignal,
  events: SessionEvents,
): void {
  const fresh = "grant" in start ? start : undefined;
  const identity: Identity =
    "grant" in start
      ? {
          keys: start.keys,
          userId: start.grant.userId,
          refreshToken: start.grant.refreshToken,
          head: "",
        }
      : start;
  const { keys } = identity;
  const { deviceId } = keys;
  const session = new AbortController();
  const ended = new AbortController();
  const bound = AbortSignal.any([session.signal, lifetime]);
  const access = new Access(keys, bound, end, fresh?.grant.accessToken);
  const removals = new BroadcastChannel(`sidekicks-revocations:${deviceId}`);
  const listeners = new Set<() => void>();
  let trust = new Trust();
  let state: ReturnType<WebAccount["feed"]> = "offline";
  let latest: DeviceListSnapshot | undefined;
  let reading: ReturnType<WebAccount["reading"]> | undefined;

  let asOf = "";
  let updating = Promise.resolve();
  let revoking: Promise<SelfRevoked> | undefined;
  let first = true;

  const account: WebAccount = {
    issuer: location.origin,
    deviceId,
    key: keys.channel,
    signal: ended.signal,
    justLinked: !!fresh,
    settings: new BrowserSettings(
      access,
      keys,
      () => {
        if (
          !latest ||
          bound.aborted ||
          state === "unverified" ||
          latest.statementHead !== trust.head
        )
          throw new Unverified();
        return trust;
      },
      async (removal) => {
        // The tab holding a machine's channel may not be the one showing Devices.
        if (removal instanceof SelfRevoked) return end(removal);
        bound.throwIfAborted();
        removals.postMessage({ statements: [removal] });
        await accept(removal);
      },
      () => account.snapshot().userHandle,
      bound,
    ),
    retry: () => retry(),
    snapshot: () => {
      if (!latest) throw new Unverified();
      return latest;
    },
    feed: () => state,
    reading: (displaced = false) => {
      if (reading && reading.displaced === displaced) return reading;
      const list = account.snapshot();
      if (state === "unverified") {
        reading = { type: "unread", reason: "unreachable", displaced };
        return reading;
      }
      const keyReplacements = Array.from(trust.replacements, ([machineId, statement]) => ({
        machineId,
        statement,
      }));
      const base = { list, displaced, keyReplacements };
      reading =
        state === "online" && list.statementHead === trust.head && !displaced
          ? { type: "live", ...base }
          : {
              type: "held",
              reason: state === "online" && !displaced ? "connecting" : "unreachable",
              asOf,
              ...base,
            };
      return reading;
    },
    statementHead: () => (bound.aborted || state === "unverified" ? null : trust.head),
    subscribe: (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    statementsAfter: (head) =>
      state === "unverified" || bound.aborted ? undefined : trust.after(head),
    refreshStatements: async (head, signal) => {
      try {
        await serialized(async () => {
          signal.throwIfAborted();
          if (!trust.contains(head)) await extend(signal);
        });
      } catch (error) {
        if (error instanceof Unverified) return false;
        throw error;
      }
      return trust.contains(head) && state !== "unverified" && !bound.aborted;
    },
    links,
    current: (pins) => {
      const active = links(pins.machine.machineId);
      return (
        !!active &&
        pins.device.deviceId === deviceId &&
        active.device.channelKey.publicKey === pins.device.channelKey.publicKey &&
        active.machine.channelKey.publicKey === pins.machine.channelKey.publicKey
      );
    },
    negotiate: async (machineId, signal) => {
      if (!links(machineId)) throw new RelayError("permissionChanged");
      try {
        return await access.call(
          "relay.negotiate",
          { machineId, transportPreferences: ["websocket"] },
          validateRelayNegotiationResponse,
          signal,
        );
      } catch (error) {
        if (signal.aborted || bound.aborted) throw new RelayError("closed");
        if (error instanceof Refused) {
          if (error.status === 403) throw new RelayError("permissionChanged");
          if (error.status < 500 && error.status !== 429) throw new RelayError("refused");
        }
        throw new RelayError("lost");
      }
    },
    pushKey: () => access.call("device.pushKey.read", {}, validateDevicePushKeyReadResponse),
    pushAddress: async (request: DevicePushAddressUpdateRequest) => {
      await access.call("device.pushAddress.update", request, empty);
    },
  };
  function links(machineId: MachineId): ChannelLinks | undefined {
    if (
      bound.aborted ||
      state === "unverified" ||
      !latest?.machines.some((row) => row.machineId === machineId && row.remoteControl)
    )
      return;
    const machine = trust.machines.get(machineId);
    const device = trust.devices.get(deviceId);
    if (machine && device) return { machine, device };
  }

  function publish() {
    reading = undefined;
    for (const listener of listeners) listener();
  }

  async function end(reason: SignedOut, announce = true) {
    if (ended.signal.aborted) return;
    if (announce && reason instanceof SelfRevoked && !bound.aborted)
      removals.postMessage({ statements: reason.forTabs() });
    const removal =
      reason instanceof SelfRevoked
        ? Promise.resolve(reason)
        : reason.revoked
          ? revoking
          : undefined;
    session.abort();
    ended.abort(removal ? new ClosingRevocation(removal) : reason);
    publish();
    let failed = false;
    try {
      await forget(deviceId, reason);
    } catch {
      failed = true;
    }
    if (!lifetime.aborted) events.ended({ failed, revoked: reason.revoked });
  }

  async function extend(signal: AbortSignal) {
    const { statements } = await access.call(
      "device.statement.list",
      { after: trust.head },
      validateDeviceStatementListResponse,
      signal,
    );
    await commit(statements);
  }

  function accept(statement: Revocation): Promise<void> {
    return serialized(async () => {
      if (!trust.contains(statement.previousHash)) await extend(bound);
      if (!trust.includes(statement)) await commit([statement]);
    });
  }

  async function commit(statements: TrustStatement[]) {
    let next: Trust;
    try {
      next = await trust.extend(
        statements,
        keys,
        identity.head,
        first ? fresh?.enrollment : undefined,
      );
    } catch (error) {
      if (error instanceof SignedOut) throw error;
      throw new Unverified();
    }
    if (!next.head) throw new Unverified();
    await remember(
      { ...identity, head: next.head },
      (head) => next.contains(head),
      first && !!fresh,
      bound,
    );
    bound.throwIfAborted();
    trust = next;
    if (!first) publish();
  }

  function serialized(work: () => Promise<void>): Promise<void> {
    const turn = updating
      .then(async () => {
        bound.throwIfAborted();
        await work();
      })
      .catch(async (error: unknown) => {
        if (error instanceof SignedOut) await end(error);
        if (error instanceof Unverified) interrupted("unverified");
        throw error;
      });
    updating = turn.catch(() => undefined);
    return turn;
  }

  function interrupted(reason: "offline" | "unverified") {
    if (bound.aborted) return;
    if (reason === "unverified" || state !== "unverified") state = reason;
    if (first) events.failed(state === "unverified");
    else publish();
  }

  async function snapshot(list: DeviceListSnapshot) {
    if (list.account.userId !== identity.userId) throw new Unverified();
    if (!list.statementHead) throw new Unverified();
    if (!trust.contains(list.statementHead)) await extend(bound);
    if (!trust.contains(list.statementHead)) throw new Unverified();
    if (trust.head !== list.statementHead) return;
    trust.checkList(list);
    if (latest && latest.userHandle !== list.userHandle) throw new Unverified();
    const credentialsChanged =
      first ||
      !latest ||
      latest.passkeys.length !== list.passkeys.length ||
      latest.passkeys.some((row, i) => row.passkeyId !== list.passkeys[i]?.passkeyId);
    const renamed = latest?.account.displayName !== list.account.displayName;
    asOf = issuedAt();
    latest = list;
    state = "online";
    if (
      renamed &&
      typeof PublicKeyCredential !== "undefined" &&
      typeof PublicKeyCredential.signalCurrentUserDetails === "function"
    ) {
      const { displayName } = list.account;
      void PublicKeyCredential.signalCurrentUserDetails({
        rpId: location.hostname,
        userId: list.userHandle,
        name: displayName,
        displayName,
      }).catch(() => undefined);
    }
    if (
      credentialsChanged &&
      typeof PublicKeyCredential !== "undefined" &&
      typeof PublicKeyCredential.signalAllAcceptedCredentials === "function"
    ) {
      void PublicKeyCredential.signalAllAcceptedCredentials({
        rpId: location.hostname,
        userId: list.userHandle,
        allAcceptedCredentialIds: [...trust.passkeys.keys()],
      }).catch(() => undefined);
    }
    if (first) {
      first = false;
      events.ready(account);
    }
    publish();
  }
  const close = watchIdentity(deviceId, (reason) => void end(reason));
  removals.onmessage = ({ data }: MessageEvent<unknown>) => {
    if (!validateDeviceStatementListResponse(data)) return;
    const statement = data.statements.at(-1);
    if (
      !statement ||
      (statement.kind !== "device.revoked" &&
        statement.kind !== "machine.removed" &&
        statement.kind !== "account.passkey.removed")
    )
      return;
    const [signer] = statement.signatures;
    if (
      statement.signatures.length !== 1 ||
      signer.signer !== "device" ||
      signer.deviceId !== deviceId
    )
      return;
    if (statement.kind === "device.revoked" && statement.deviceId === deviceId) {
      // Verify locally without waiting behind an issuer read or requesting
      // a missing prefix using revoked credentials.
      if (!latest || bound.aborted || state === "unverified" || revoking) return;
      revoking = trust.selfRevocation(data.statements, keys);
      void revoking.then(
        (reason) => end(reason, false),
        () => {
          revoking = undefined;
        },
      );
      return;
    }
    if (data.statements.length !== 1) return;
    void accept(statement).catch(() => {
      if (!bound.aborted) retry();
    });
  };
  bound.addEventListener(
    "abort",
    () => {
      close();
      removals.close();
    },
    { once: true },
  );
  const retry = follow(access, bound, {
    snapshot: (list) => serialized(() => snapshot(list)),
    interrupted,
    signedOut: end,
  });
}
