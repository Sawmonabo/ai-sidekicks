// One native child per authenticated destination. Its subscription and all
// window ports end with the local link. Only a fresh selection can replace it.
import {
  validateMachineConnectionState,
  type MachineConnectionState,
  type MachineConnectionSubscribeRequest,
} from "@ai-sidekicks/contracts/machine/connection";
import {
  remoteCompatibility,
  remoteStatus,
  type MainProcessState,
} from "#shared/daemon/status-topic.js";
import type { PresenceHeartbeatSendRequest } from "@ai-sidekicks/contracts/presence";
import { selectionKey } from "#shared/daemon/selection.js";
import type { LinkedAttention } from "./linked-attention.js";
import type { ClientHelperDaemonClient } from "./addon.js";
import { ClientConnection } from "./connection.js";
import type { ClientHelperParentPort, ClientHelperWindowPort } from "./messages.js";
import { wireErrorOf } from "./wire-error.js";

/** Documents choosing the same verified machine share one port owner. */
export class Targets {
  readonly #targets = new Map<string, Target>();
  #local: ClientHelperDaemonClient | undefined;

  readonly #attention: LinkedAttention;
  #heartbeat: PresenceHeartbeatSendRequest | undefined;

  public constructor(attention: LinkedAttention) {
    this.#attention = attention;
  }

  /** The same timer, focus and lock changes reach all connected computers. */
  public presence(request: PresenceHeartbeatSendRequest): void {
    this.#heartbeat = request;
    for (const target of this.#targets.values()) target.presence(request);
  }

  public serve(
    parent: ClientHelperParentPort,
    selection: MachineConnectionSubscribeRequest,
    windowId: number,
    port: ClientHelperWindowPort,
  ): void {
    const local = this.#local;
    if (!local) {
      port.close();
      return;
    }
    const key = selectionKey(selection);
    let target = this.#targets.get(key);
    if (!target) {
      target = new Target(
        parent,
        selection,
        this.#attention,
        () => this.#heartbeat,
        () => this.#targets.delete(key),
      );
      this.#targets.set(key, target);
      target.serve(windowId, port);
      void target.select(local);
    } else target.serve(windowId, port);
  }

  /** A save cannot create a replacement target or fall back to a different one. */
  public selected(selection: MachineConnectionSubscribeRequest): ClientConnection | undefined {
    return this.#targets.get(selectionKey(selection))?.connection;
  }

  public connect(local: ClientHelperDaemonClient): void {
    this.#local = local;
  }

  public disconnect(): void {
    this.#heartbeat = undefined;
    this.#local = undefined;
    for (const target of this.#targets.values()) target.close();
  }
}

class Target {
  readonly #ports = new Map<ClientHelperWindowPort, () => void>();
  public readonly connection: ClientConnection;
  readonly #selection: MachineConnectionSubscribeRequest;
  readonly #attention: LinkedAttention;
  readonly #presence: () => PresenceHeartbeatSendRequest | undefined;
  readonly #release: () => void;
  #closed = false;
  #client: ClientHelperDaemonClient | undefined;
  #generation: number | undefined;
  #status: MainProcessState;

  public constructor(
    parent: ClientHelperParentPort,
    selection: MachineConnectionSubscribeRequest,
    attention: LinkedAttention,
    presence: () => PresenceHeartbeatSendRequest | undefined,
    release: () => void,
  ) {
    this.#attention = attention;
    this.#presence = presence;
    this.#selection = selection;
    this.#release = release;
    this.#status = remoteStatus(selection.machineId, undefined);
    this.connection = new ClientConnection(
      parent,
      (held, json) => attention.receive(selection, held, json),
      () => {
        if (this.#status.connection.kind !== "connected")
          void this.#client?.reconnect?.().catch(() => this.#refused());
      },
    );
  }
  public presence(request: PresenceHeartbeatSendRequest): void {
    // An incompatible peer admits reads only. Presence is a mutation.
    if (this.#status.remote?.state === "connected") this.connection.sendPresence(request);
  }

  public serve(windowId: number, port: ClientHelperWindowPort): void {
    const close = this.connection.serveWindow(windowId, port, () => {
      this.#ports.delete(port);
      if (!this.#ports.size) this.close();
    });
    this.#ports.set(port, close);
    port.postMessage({ kind: "machine.status", status: this.#status });
  }

  public close(): void {
    if (this.#closed) return;
    this.#closed = true;
    this.#release();
    this.#attention.release(this.#selection);
    this.connection.close();
    for (const [port, release] of this.#ports) {
      release();
      port.close();
    }
    if (this.#client) void this.#client.close().catch(() => undefined);
    this.#client = undefined;
  }

  public async select(local: ClientHelperDaemonClient): Promise<void> {
    // A callback can arrive before the promise that carries its client.
    let pending: MachineConnectionState | undefined;
    try {
      const result = await local.selectMachine?.(this.#selection, (state: unknown) => {
        if (this.#closed) return;
        if (!validateMachineConnectionState(state)) {
          this.#refused();
          return;
        }
        if (this.#client) this.#read(this.#client, state);
        else pending = state;
      });
      if (this.#closed) {
        await result?.client?.close();
        return;
      }
      if (!result?.client) {
        this.#refused(result?.error ? wireErrorOf(result.error).data?.type : undefined);
        return;
      }
      this.#client = result.client;
      if (pending) this.#read(result.client, pending);
    } catch {
      this.#refused();
    }
  }

  #refused(code?: string): void {
    const reason =
      code === "channel.decryptionFailed" || code === "channel.noCommonProfile"
        ? "keyUnverified"
        : "unreachable";
    this.#publish(remoteStatus(this.#selection.machineId, undefined, reason));
    this.close();
  }

  #read(client: ClientHelperDaemonClient, state: MachineConnectionState): void {
    if (state.state === "refused") {
      this.#refused(state.code);
      return;
    }
    const { machineId } = this.#selection;
    // A fast reopen can coalesce the two status transitions. Invalidate
    // readers on the old generation before publishing the new one.
    if (
      state.state === "connecting" ||
      (this.#generation !== undefined && this.#generation !== state.generation)
    ) {
      this.#attention.release(this.#selection);
      this.connection.close();
      this.connection.interrupted();
      this.#generation = undefined;
      this.#publish(remoteStatus(machineId, undefined, "unreachable", true));
      if (state.state === "connecting") return;
    }
    const response = state.initializeResponse;
    const status = remoteCompatibility(response);
    if (!status) {
      this.#refused();
      return;
    }
    if (this.#generation === state.generation) return;
    this.#generation = state.generation;
    this.connection.connected(client, response);
    if (response.compatible) {
      this.connection.resume();
      const heartbeat = this.#presence();
      if (heartbeat) this.connection.sendPresence(heartbeat);
    }
    this.#publish(remoteStatus(machineId, response.deviceId, status));
  }

  #publish(status: MainProcessState): void {
    this.#status = status;
    for (const port of this.#ports.keys()) port.postMessage({ kind: "machine.status", status });
  }
}
