// One sign-in per issuer (the app's own origin). Web Locks serialize refresh rotation
// across tabs. A stale tab can neither replace a new identity nor consume its grant.
import type { DeviceId } from "@ai-sidekicks/contracts/trust-statement";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import {
  DATABASE,
  type BrowserKeys,
  type Identity,
  saved,
  save,
} from "#renderer/store/persistence/web-account.js";

import { Unverified } from "./trust.js";
import { forgetNotifications } from "../notifications/link.js";

import {
  checked,
  type Check,
  type Procedures,
  refresh,
  SignedOut,
  startRequest,
} from "./request.js";

export class Access {
  readonly #keys: BrowserKeys;
  readonly #signal: AbortSignal;
  readonly #expired: (reason: SignedOut) => Promise<void>;
  #token: string | undefined;
  constructor(
    keys: BrowserKeys,
    signal: AbortSignal,
    expired: (reason: SignedOut) => Promise<void>,
    accessToken?: string,
  ) {
    this.#keys = keys;
    this.#signal = signal;
    this.#expired = expired;
    this.#token = accessToken;
  }

  async call<M extends keyof Procedures>(
    method: M,
    params: Procedures[M]["params"],
    check: Check<Procedures[M]["result"]>,
    signal: AbortSignal = this.#signal,
  ): Promise<Procedures[M]["result"]> {
    return checked(await this.request(method, params, signal), check);
  }

  async request<M extends keyof Procedures>(
    method: M,
    params: Procedures[M]["params"],
    signal: AbortSignal,
  ): Promise<Response> {
    const bound = AbortSignal.any([signal, this.#signal]);
    const token = this.#token ?? (await this.#renew(undefined));
    const response = await startRequest(method, params, bound, this.#keys, token);
    if (
      response.status !== 401 ||
      !response.headers.get("WWW-Authenticate")?.includes("invalid_token")
    )
      return response;
    await response.body?.cancel();
    const fresh = await this.#renew(token);
    return startRequest(method, params, bound, this.#keys, fresh);
  }

  #renew(old: string | undefined): Promise<string> {
    return navigator.locks
      .request(DATABASE, { signal: this.#signal }, async () => {
        if (this.#token && this.#token !== old) return this.#token;
        const identity = await saved();
        if (identity?.keys.deviceId !== this.#keys.deviceId) throw new SignedOut();
        const result = await refresh(this.#keys, identity.refreshToken, this.#signal);
        await save({ ...identity, refreshToken: result.refresh_token });
        this.#token = result.access_token;
        return result.access_token;
      })
      .catch(async (error: unknown) => {
        if (error instanceof SignedOut) await this.#expired(error);
        throw error;
      });
  }
}

export function watchIdentity(id: DeviceId, onEnd: (reason: SignedOut) => void): () => void {
  const channel = new BroadcastChannel(DATABASE);
  channel.onmessage = ({ data }: MessageEvent<unknown>) => {
    if (!data || typeof data !== "object" || !("id" in data) || data.id !== id) return;
    if ("revoked" in data && typeof data.revoked === "boolean") onEnd(new SignedOut(data.revoked));
  };
  return () => channel.close();
}

export async function remember(
  identity: Identity,
  contains: (head: string) => boolean,
  fresh: boolean,
  signal: AbortSignal,
): Promise<void> {
  await navigator.locks.request(DATABASE, { signal }, async () => {
    const prior = await saved();
    if (!prior) {
      if (!fresh) throw new SignedOut();
    } else {
      if (prior.keys.deviceId !== identity.keys.deviceId) throw new SignedOut();
      if (!contains(prior.head)) throw new Unverified();
      if (prior.head === identity.head) return;
      identity = { ...prior, head: identity.head };
    }
    await save(identity);
  });
}

export async function whileLinked<T>(
  id: DeviceId,
  signal: AbortSignal,
  change: (identity: Identity) => Promise<T>,
): Promise<T> {
  return navigator.locks.request(DATABASE, { signal }, async () => {
    const identity = await saved();
    if (identity?.keys.deviceId !== id) throw new SignedOut();
    signal.throwIfAborted();
    return change(identity);
  });
}

/** Only a relay displacement parks a machine across tabs. Only Connect here clears it. */
export function relayDisplaced(
  id: DeviceId,
  machine: MachineId,
  signal: AbortSignal,
  action: "check" | "park" | "resume",
): Promise<boolean> {
  return whileLinked(id, signal, async (identity) => {
    const parked = new Set(identity.displaced);
    const before = parked.has(machine);
    if (action === "park") parked.add(machine);
    if (action === "resume") parked.delete(machine);
    if (before !== parked.has(machine)) await save({ ...identity, displaced: [...parked] });
    return parked.has(machine);
  });
}

export async function forget(id: DeviceId, reason: SignedOut): Promise<void> {
  await navigator.locks.request(DATABASE, async () => {
    const identity = await saved();
    if (identity?.keys.deviceId !== id) return;
    await save(undefined);
    const notify = new BroadcastChannel(DATABASE);
    notify.postMessage({ id, revoked: reason.revoked } satisfies IdentityEnded);
    notify.close();
    await forgetNotifications(id);
  });
}

interface IdentityEnded {
  id: DeviceId;
  revoked: boolean;
}
