import {
  ChannelError,
  runDeviceChannel,
  type ChannelLinks,
  type DeviceEndpoint,
} from "@ai-sidekicks/channel";
import { openRelay, RelayError, type RelaySocket } from "@ai-sidekicks/channel/relay/websocket";
import {
  DEVICE_METHOD_DESCRIPTORS,
  validateDeviceTrustedListResponse,
  type DeviceStatementApplyRequest,
  type DeviceTrustedListResponse,
} from "@ai-sidekicks/contracts/device";
import { KEYED_CALL_RESEND_WINDOW_MS } from "@ai-sidekicks/contracts/jsonrpc/message";
import {
  HANDSHAKE_DEADLINE_MS,
  LINK_REOPEN_WINDOW_MS,
} from "@ai-sidekicks/contracts/jsonrpc/negotiation";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import {
  RELAY_DOMAIN_MAX_LEN,
  RELAY_MACHINE_LABEL_BYTES,
} from "@ai-sidekicks/contracts/relay/negotiation";
import type { WindowMethodDescriptor } from "#shared/daemon/method-bindings.js";
import {
  connectionTaken,
  remoteCompatibility,
  remoteStatus,
  type MainProcessState,
  type RemoteState,
} from "#shared/daemon/status-topic.js";
import type { ServedDaemonCall } from "#shared/preload-api.js";
import { RealClock } from "#renderer/lib/clock.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { ReopenBackoff } from "../../transport/reopen-backoff.js";
import type { WebAccount } from "../account.js";
import { relayDisplaced } from "../account/identity.js";
import { ClosingRevocation } from "../account/trust.js";
import { digest, hex, utf8 } from "../encoding.js";
import { Connection, LostCall } from "./connection.js";
import { subscribeNetworkChange } from "./network.js";
import { ownMachine } from "./ownership.js";

/** One selected destination. A carrier handover is invisible to this owner. A fresh
 * initialization publishes the edge on which the existing stream readers resume. */
export class MachineLink {
  readonly #account: WebAccount;
  readonly #machineId: MachineId;
  readonly #clock = new RealClock();
  readonly #backoff = new ReopenBackoff(this.#clock);
  readonly #changes = new Emitter<MainProcessState>("machine state");
  readonly #release: () => void;
  #attempt: AbortController | undefined;
  #links: ChannelLinks | undefined;
  #current: Connection | undefined;
  #delegation: { readonly zone: string } | undefined;
  #parked = false;
  #closed = false;
  #wake: (() => void) | undefined;
  #state: MainProcessState;
  #nextId = 0;

  public constructor(account: WebAccount, machineId: MachineId) {
    this.#account = account;
    this.#machineId = machineId;
    this.#state = this.#reading();
    const changed = account.subscribe(() => this.#check());
    const network = subscribeNetworkChange(() => {
      if (this.#closed || this.#parked) return;
      if (navigator.onLine && this.#wake) this.#wake();
      else if (!this.#current) this.#check();
    });
    const close = (): void => this.close();
    account.signal.addEventListener("abort", close, { once: true });
    this.#release = () => {
      changed();
      network();
      account.signal.removeEventListener("abort", close);
    };
    if (account.signal.aborted) this.close();
    else this.#check();
  }

  public get current(): Connection | undefined {
    return this.#current;
  }

  /** A fresh negotiation replaces even a delegation with the same DNS name. */
  public get delegation(): { readonly zone: string } | undefined {
    if (
      !this.#current ||
      !this.#links ||
      !this.#account.current(this.#links) ||
      this.#state.remote?.state !== "connected"
    )
      return undefined;
    return this.#delegation;
  }

  public get connecting(): boolean {
    return this.#state.connection.kind === "connecting";
  }

  public watch(handler: (state: MainProcessState) => void): () => void {
    const release = this.#changes.subscribe(handler);
    handler(this.#state);
    return release;
  }

  public reconnect(take: boolean): void {
    if (this.#closed || this.#current || take !== connectionTaken(this.#state.remote?.state))
      return;
    if (take) {
      this.#attempt?.abort();
      this.#attempt = undefined;
    }
    this.#parked = false;
    if (this.#wake) this.#wake();
    else this.#check(true);
  }

  public close(): void {
    if (this.#closed) return;
    this.#closed = true;
    this.#release();
    const current = this.#current;
    this.#current = undefined;
    const attempt = this.#attempt;
    const reason: unknown = this.#account.signal.reason;
    const reply =
      attempt &&
      this.#links &&
      this.#state.remote?.state === "connected" &&
      reason instanceof ClosingRevocation
        ? current?.revoke(reason.verified, this.#links)
        : undefined;
    if (attempt && reply) {
      // Closing the carrier cancels an outstanding apply at the machine.
      // Give the existing writer one bounded attempt, independent of sign-out.
      const deadline = this.#clock.scheduleTimeout(() => attempt.abort(), 1_000);
      const stop = (): void => {
        this.#clock.cancel(deadline);
        attempt.abort();
      };
      void reply.then(stop, stop);
    } else attempt?.abort();
    this.#publish("offline");
    this.#changes.clear();
  }

  /** Only an acknowledged identity may send. A keyed request can be replayed once
   * to that same machine, still within both the receipt and link recovery windows. */
  public async call<Value>(
    descriptor: WindowMethodDescriptor,
    params: unknown,
    signal?: AbortSignal,
  ): Promise<ServedDaemonCall<Value>> {
    const current = this.#current;
    const links = this.#links;
    if (!current || !links) throw new LostCall(undefined);
    const original = descriptor.keyed ? structuredClone(params) : params;
    try {
      return await current.call<Value>(descriptor, original, signal);
    } catch (error) {
      if (!descriptor.keyed || !(error instanceof LostCall) || error.sentAt === undefined)
        throw error;
      const deadline = Math.min(
        error.sentAt + KEYED_CALL_RESEND_WINDOW_MS,
        this.#clock.now() + LINK_REOPEN_WINDOW_MS,
      );
      const next = await this.#replacement(links, deadline, error, signal);
      return next.call<Value>(descriptor, original, signal, deadline);
    }
  }

  #replacement(
    links: ChannelLinks,
    deadline: number,
    failure: LostCall,
    signal?: AbortSignal,
  ): Promise<Connection> {
    return new Promise((resolve, reject) => {
      const finish = (): void => {
        if (
          !signal?.aborted &&
          !this.#closed &&
          !this.#parked &&
          this.#state.remote?.state !== "anotherTab" &&
          this.#account.current(links) &&
          this.#clock.now() < deadline
        ) {
          if (!this.#current) return;
          resolve(this.#current);
        } else reject(signal?.aborted ? signal.reason : failure);
        this.#clock.cancel(expiry);
        release();
        signal?.removeEventListener("abort", finish);
      };
      const expiry = this.#clock.scheduleTimeout(finish, Math.max(0, deadline - this.#clock.now()));
      const release = this.#changes.subscribe(finish);
      signal?.addEventListener("abort", finish, { once: true });
      finish();
    });
  }

  #reading(state?: RemoteState, retrying = false): MainProcessState {
    return remoteStatus(
      this.#machineId,
      this.#current ? this.#account.deviceId : undefined,
      state,
      retrying,
    );
  }

  #publish(state?: RemoteState, retrying = false): void {
    this.#state = this.#reading(state, retrying);
    this.#changes.emit(this.#state);
  }

  #check(explicit = false): void {
    if (this.#closed) return;
    const entry = this.#account
      .snapshot()
      .machines.find((machine) => machine.machineId === this.#machineId);
    const links = entry?.remoteControl ? this.#account.links(this.#machineId) : undefined;
    if (this.#links && (!links || !this.#account.current(this.#links))) {
      this.#attempt?.abort();
      this.#links = undefined;
      this.#attempt = undefined;
      this.#parked = false;
    }
    if (!links || !entry) {
      this.#publish("unreachable");
      return;
    }
    if (this.#parked || this.#current || this.#attempt) return;
    if (!explicit && !navigator.onLine) {
      this.#publish("offline", true);
      return;
    }
    if (!explicit && !entry.reachable && this.#account.feed() === "online") {
      if (this.#state.remote?.state !== "unreachable") this.#publish("unreachable", true);
      return;
    }
    this.#links = links;
    const attempt = new AbortController();
    this.#attempt = attempt;
    const take = explicit && connectionTaken(this.#state.remote?.state);
    if (explicit) this.#publish();
    void ownMachine(
      this.#account.deviceId,
      this.#machineId,
      attempt.signal,
      take,
      () => this.#publish("anotherTab"),
      async () => {
        if (this.#state.remote?.state === "anotherTab") this.#publish();
        await this.#run(links, attempt);
      },
    ).catch((error: unknown) => {
      if (attempt.signal.aborted) return;
      // Preemption rejects the election promise. Abort every carrier before
      // rejoining the queue so a stale retry never contends with the new owner.
      if (error instanceof DOMException && error.name === "AbortError") {
        attempt.abort();
        this.#attempt = undefined;
        this.#parked = false;
        this.#publish("anotherTab");
        this.#check();
      } else this.#park(error, attempt);
    });
  }

  async #run(links: ChannelLinks, attempt: AbortController): Promise<void> {
    const { signal } = attempt;
    while (!signal.aborted) {
      const opening = new AbortController();
      let authenticated: ChannelLinks | undefined;
      const lifetime = AbortSignal.any([signal, opening.signal]);
      const endpoint: DeviceEndpoint = {
        links,
        key: this.#account.key,
        current: (pin) =>
          !signal.aborted && (this.#closed ? pin === authenticated : this.#account.current(pin)),
        open: (pin, linkSignal) => {
          if (this.#closed) throw new ChannelError();
          authenticated = pin;
          return this.#open(pin, linkSignal, attempt, opening);
        },
        reconnectRelay: (failure, backupSignal) => this.#restore(failure, backupSignal),
        subscribeNetworkChange,
      };
      const opened = this.#clock.now();
      try {
        const socket = await this.#dial(lifetime);
        await runDeviceChannel(socket, endpoint, lifetime);
      } catch (error) {
        if (signal.aborted || this.#closed) return;
        if (
          terminal(error) &&
          !(
            authenticated &&
            error instanceof ChannelError &&
            error.refusal === "channel.decryptionFailed"
          )
        ) {
          if (error instanceof RelayError && error.reason === "displaced")
            await this.#displaced(attempt);
          else this.#park(error, attempt);
          return;
        }
      } finally {
        opening.abort();
      }
      if (signal.aborted || this.#closed) return;
      this.#publish(navigator.onLine ? "unreachable" : "offline", true);
      this.#backoff.noteEnded(opened);
      await this.#wait(signal);
    }
  }

  async #displaced(attempt: AbortController): Promise<void> {
    // Keep the connection lock until every waiting tab can see the stop. If
    // storage fails, keep it here until Connect here or the end of this link.
    this.#parked = true;
    this.#publish("displaced");
    try {
      await relayDisplaced(this.#account.deviceId, this.#machineId, this.#account.signal, "park");
    } catch (error) {
      if (attempt.signal.aborted) return;
      recordRejectedRequest("services/web/channel", "displacement-not-saved", error);
      await new Promise<void>((resolve) =>
        attempt.signal.addEventListener("abort", () => resolve(), { once: true }),
      );
    }
    if (!attempt.signal.aborted) {
      attempt.abort();
      this.#attempt = undefined;
    }
  }

  #park(error: unknown, attempt: AbortController): void {
    if (attempt.signal.aborted) return;
    this.#parked = true;
    attempt.abort();
    this.#attempt = undefined;
    this.#publish(
      error instanceof RelayError && error.reason === "displaced"
        ? "displaced"
        : error instanceof ChannelError && error.refusal === "channel.decryptionFailed"
          ? "keyUnverified"
          : "unreachable",
    );
  }

  async #dial(signal: AbortSignal): Promise<RelaySocket> {
    if (this.#closed) throw new RelayError("closed");
    const requestedAt = performance.now();
    const answer = await this.#account.negotiate(this.#machineId, signal);
    if (this.#closed) throw new RelayError("closed");
    const socket = await openRelay(this.#account.issuer, answer, requestedAt, signal);
    const zone = socket.webPortZone;
    if (zone !== undefined) {
      let live = true;
      const delegation = { zone };
      void socket.closed.then(() => {
        live = false;
        if (this.#delegation === delegation) this.#delegate(undefined);
      });
      // A failed optional address check cannot interrupt the ordinary relay.
      void this.#verifiedZone(zone).then(
        (valid) => {
          if (valid && live && !signal.aborted) this.#delegate(delegation);
        },
        () => undefined,
      );
    }
    return socket;
  }

  async #verifiedZone(zone: string): Promise<boolean> {
    const domain = new URL(this.#account.issuer).hostname.replace(/\.$/u, "");
    // URL canonicalizes IPv4 to dotted decimal. The negotiated DNS grammar excludes IPv6.
    if (!domain.includes(".") || domain.length > RELAY_DOMAIN_MAX_LEN || /^[0-9.]+$/u.test(domain))
      return false;
    const label = hex((await digest(utf8(this.#machineId))).subarray(0, RELAY_MACHINE_LABEL_BYTES));
    return zone === `${label}.${domain}`;
  }

  #delegate(delegation: { readonly zone: string } | undefined): void {
    this.#delegation = delegation;
    // The backup may change while a direct carrier keeps the channel connected.
    if (this.#current && this.#state.remote?.state === "connected") this.#publish("connected");
  }

  /** The retained direct pipe still owns all work. Only the backup reconnects. */
  async #restore(failure: ChannelError, signal: AbortSignal): Promise<RelaySocket> {
    let error: unknown = failure;
    while (!this.#closed && !signal.aborted && !terminal(error)) {
      await this.#wait(signal);
      signal.throwIfAborted();
      try {
        return await this.#dial(signal);
      } catch (next) {
        error = next;
      }
    }
    throw error;
  }

  #wait(signal: AbortSignal): Promise<void> {
    if (signal.aborted) return Promise.resolve();
    return new Promise((resolve) => {
      const resume = (): void => {
        this.#wake = undefined;
        this.#backoff.cancel();
        signal.removeEventListener("abort", resume);
        resolve();
      };
      signal.addEventListener("abort", resume, { once: true });
      this.#wake = resume;
      this.#backoff.schedule(resume);
    });
  }

  #open(
    pin: ChannelLinks,
    signal: AbortSignal,
    attempt: AbortController,
    opening: AbortController,
  ): Connection {
    const deadline = this.#clock.scheduleTimeout(() => opening.abort(), HANDSHAKE_DEADLINE_MS);
    const connection = new Connection(
      pin.device.deviceId,
      signal,
      this.#clock,
      () => this.#nextId++,
      () => {
        this.#clock.cancel(deadline);
        if (this.#current === connection) {
          this.#current = undefined;
          this.#publish(
            navigator.onLine ? "unreachable" : "offline",
            !this.#closed && !this.#parked,
          );
        }
      },
    );
    void connection.initialized
      .then(async (response) => {
        if (signal.aborted) return;
        const state = remoteCompatibility(response);
        if (!state) throw new ChannelError();
        if (response.compatible) await this.#followStatements(connection, pin, signal, attempt);
        if (signal.aborted || !this.#account.current(pin)) return;
        this.#clock.cancel(deadline);
        this.#current = connection;
        this.#publish(state);
      })
      .catch((error: unknown) => {
        if (!signal.aborted) {
          if (error instanceof ChannelError) this.#park(error, attempt);
          else opening.abort();
        }
      });
    return connection;
  }

  async #followStatements(
    connection: Connection,
    pin: ChannelLinks,
    signal: AbortSignal,
    attempt: AbortController,
  ): Promise<void> {
    const account = this.#account;
    const { value } = await connection.call<DeviceTrustedListResponse>(
      DEVICE_METHOD_DESCRIPTORS["device.trusted.list"],
      {},
      signal,
    );
    if (!validateDeviceTrustedListResponse(value)) throw new ChannelError();
    const { statementHead } = value;
    if (
      !account.statementsAfter(statementHead) &&
      !(await account.refreshStatements(statementHead, signal))
    )
      throw new ChannelError();
    connection.acknowledgedHead = statementHead;
    let applying = false;
    const advance = async (): Promise<void> => {
      if (applying) return;
      applying = true;
      try {
        while (!signal.aborted && account.current(pin)) {
          const head = connection.acknowledgedHead;
          if (!head) throw new ChannelError();
          const updates = account.statementsAfter(head);
          if (!updates) throw new ChannelError();
          const [first, ...rest] = updates;
          if (!first) return;
          const target = account.statementHead();
          if (!target || target === head) throw new ChannelError();
          const params: DeviceStatementApplyRequest = { statements: [first, ...rest] };
          await connection.call(
            DEVICE_METHOD_DESCRIPTORS["device.statement.apply"],
            params,
            signal,
          );
          connection.acknowledgedHead = target;
        }
      } finally {
        applying = false;
      }
    };
    signal.throwIfAborted();
    const release = account.subscribe(() => {
      if (!applying && !signal.aborted)
        void advance().catch((error: unknown) => {
          if (!this.#closed && !signal.aborted) this.#park(error, attempt);
        });
    });
    signal.addEventListener("abort", release, { once: true });
    await advance();
  }
}

function terminal(error: unknown): boolean {
  return (
    error instanceof ChannelError &&
    (!!error.refusal ||
      (error instanceof RelayError &&
        (error.reason === "displaced" ||
          error.reason === "permissionChanged" ||
          error.reason === "refused")))
  );
}
