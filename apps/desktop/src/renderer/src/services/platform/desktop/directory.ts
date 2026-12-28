// The console starts here, even without an account. Only a live signed reading
// may open a new target. An interruption holds the views and their last bell entries.
import type { MachineConnectionSubscribeRequest } from "@ai-sidekicks/contracts/machine/connection";
import type { MachineEntry, DeviceListReading } from "@ai-sidekicks/contracts/device";
import { validateMachineId, type MachineId } from "@ai-sidekicks/contracts/machine/id";
import { selectionKey } from "#shared/daemon/selection.js";
import type { MainProcessState } from "#shared/daemon/status-topic.js";
import type { PreloadApi } from "#shared/preload-api.js";
import { Emitter } from "#renderer/lib/emitter.js";
import {
  combinedBell,
  type BellReading,
  type MachineBell,
  type MachineReading,
} from "#renderer/store/attention/bell.js";
import { followProjection } from "../../daemon/attention.js";
import { deviceAccountFor } from "../../daemon/devices.js";
import { subscribeDaemonStatus } from "../../daemon/status.js";
import { machineSettingsHolder } from "../../machine-settings/holder.js";
import type { PlatformBridge } from "../bridge.js";
import { locateSession } from "../remote.js";
import { SessionOwners } from "../session-owners.js";
import { openTarget } from "./target.js";

/** One directory per desktop document. Switching views never opens a second port. */
export class DesktopDirectory {
  readonly local: PlatformBridge;
  readonly #preload: PreloadApi;
  readonly #changes = new Emitter<void>("desktop computers");
  readonly #projections = new Emitter<void>("desktop notifications");
  readonly #entries = new Map<MachineId, Entry>();
  #reading: DirectoryReading = { localId: undefined, machines: [] };
  #bell: BellReading = { phase: "reading" };
  #initial = Promise.withResolvers<void>();
  #owner: MachineConnectionSubscribeRequest["account"] | undefined;
  #online = false;
  readonly subscribe = (changed: () => void): (() => void) => this.#changes.subscribe(changed);
  readonly snapshot = (): DirectoryReading => this.#reading;
  readonly sessionOwners = new SessionOwners(this);
  readonly bell: MachineBell = {
    subscribe: (changed) => this.#projections.subscribe(changed),
    snapshot: () => this.#bell,
  };

  constructor(local: PlatformBridge, preload: PreloadApi) {
    this.local = Object.assign(local, { desktop: { local, directory: this } });
    this.#preload = preload;
  }

  forMachine(id: MachineId): PlatformBridge | undefined {
    return this.#entries.get(id)?.bridge;
  }

  /** A queued click must not follow a replacement account, key or port. */
  owns(source: MachineConnectionSubscribeRequest): boolean {
    const entry = this.#entries.get(source.machineId);
    const active = entry?.connected && entry.activeSelection?.();
    return !!active && selectionKey(source) === selectionKey(active);
  }

  async locate(sessionId: string, signal: AbortSignal): Promise<MachineId | undefined> {
    signal.throwIfAborted();
    const cancel = Promise.withResolvers<never>();
    const abort = () => cancel.reject(signal.reason);
    signal.addEventListener("abort", abort, { once: true });
    try {
      await Promise.race([this.#initial.promise, cancel.promise]);
    } finally {
      signal.removeEventListener("abort", abort);
    }
    return locateSession(this.#entries.values(), sessionId, signal, (id) => this.#entries.get(id));
  }

  /** Install after React commits the document, never while resolving a candidate bridge. */
  start(): () => void {
    const settings = machineSettingsHolder.acquire(this.local);
    const account = deviceAccountFor(this.local);
    let following: NonNullable<typeof account.state>["devices"];
    let release: (() => void) | undefined;
    const follow = (): void => {
      const held = following?.state;
      if (
        !this.#online ||
        !following ||
        !held ||
        account.state?.connection !== this.local.transportReconnect.connection
      )
        return;
      if (held.status === "served") {
        const current = held.value;
        if (current.type === "unread") {
          if (current.reason === "signedOut") this.#reset();
        } else this.#list(current);
      }
      this.#initial.resolve();
    };
    const sync = (): void => {
      const state = account.state;
      const { reading, readRefusal } = settings.snapshot();
      if (!this.#online || !this.#reading.localId) return;
      if (!reading || !state) {
        if (readRefusal) this.#initial.resolve();
        return;
      }
      if (state.reply.status !== "served" && reading.settings.remoteControl) {
        this.#initial.resolve();
        return;
      }
      const signed = state.reply.status === "served" ? state.reply.value : undefined;
      const owner =
        signed?.state === "signedIn" && signed.relayOrigin !== null
          ? { expectedRelayOrigin: signed.relayOrigin, expectedUserId: signed.userId }
          : undefined;
      const next = reading.settings.remoteControl ? state.devices : undefined;
      if (next !== following) {
        release?.();
        release = undefined;
        following = next;
      }
      if (
        owner?.expectedRelayOrigin !== this.#owner?.expectedRelayOrigin ||
        owner?.expectedUserId !== this.#owner?.expectedUserId ||
        !reading.settings.remoteControl
      ) {
        this.#owner = owner;
        this.#reset();
      }
      if (!next) {
        this.#initial.resolve();
        return;
      }
      if (!release) {
        release = next.watch(follow);
        follow();
      }
    };
    settings.start();
    const unsubscribeSettings = settings.subscribe(sync);
    const unsubscribeAccount = account.watch(sync);
    const unsubscribeStatus = subscribeDaemonStatus(this.local, (status) => {
      if (
        status.connection.kind === "connecting" ||
        status.connection.kind === "unreported" ||
        status.connection.kind === "starting" ||
        status.connection.kind === "repairing"
      )
        return;
      const id = status.deviceId;
      if (status.connection.kind !== "connected" || !validateMachineId(id)) {
        this.#online = false;
        if (this.#reading.localId) this.#entries.get(this.#reading.localId)?.report(status);
        this.#initial.resolve();
        return;
      }
      this.#online = true;
      if (id !== this.#reading.localId) {
        this.#clear();
        this.#reading = { localId: id, machines: [] };
        this.#add(id);
        this.#changes.emit();
      }
      this.#entries.get(id)?.report(status);
      sync();
    });
    return () => {
      unsubscribeStatus();
      unsubscribeAccount();
      unsubscribeSettings();
      release?.();
      this.#online = false;
      this.#clear();
      this.#reading = { localId: undefined, machines: [] };
      this.#initial.resolve();
      this.#initial = Promise.withResolvers<void>();
    };
  }

  #list(reading: Exclude<DeviceListReading, { type: "unread" }>): void {
    const { machines } = reading.list;
    const { localId } = this.#reading;
    const replacements = new Map(
      reading.keyReplacements.map((change) => [change.machineId, change.statement]),
    );
    const allowed = new Set(
      machines.filter((row) => row.remoteControl).map((row) => row.machineId),
    );
    for (const [id, entry] of this.#entries) {
      if (id !== localId && (!allowed.has(id) || entry.replacement !== replacements.get(id)))
        this.#remove(id, entry);
    }
    this.#reading = { localId, machines };
    for (const row of machines) {
      const id = row.machineId;
      const head = reading.list.statementHead;
      if (id !== localId && reading.type === "live" && allowed.has(id) && head && this.#owner) {
        const selection = { machineId: id, account: this.#owner, statementHead: head };
        const active = this.#entries.get(id);
        if (active) active.follow?.(selection);
        else this.#add(id, selection, replacements.get(id));
      }
      const entry = this.#entries.get(id);
      if (entry)
        entry.projection = {
          ...entry.projection,
          source: {
            machineId: id,
            ...(entry.projection.source.machineBehind && { machineBehind: true }),
            ...(machines.length > 1 || id !== localId ? { name: row.name } : {}),
          },
        };
    }
    this.#publish();
    this.#changes.emit();
  }

  #add(id: MachineId, selection?: MachineConnectionSubscribeRequest, replacement?: string): void {
    const lifetime = new AbortController();
    const opened = Promise.withResolvers<void>();
    const target = selection
      ? openTarget(this.local.desktop!, this.#preload, selection, lifetime.signal)
      : undefined;
    const bridge = target?.bridge ?? this.local;
    const report = (status: MainProcessState): void => this.#report(entry, status);
    let release: (() => void) | undefined;
    const entry: Entry = {
      bridge,
      follow: target?.follow,
      activeSelection: target?.activeSelection,
      machine: {
        machineId: id,
        daemon: bridge.daemon,
        transportReconnect: bridge.transportReconnect,
      },
      replacement,
      projection: { source: { machineId: id }, last: undefined, failure: undefined },
      connected: false,
      open: opened.resolve,
      projectionRelease: undefined,
      opened: opened.promise,
      report,
      close: () => {
        release?.();
        entry.projectionRelease?.();
        lifetime.abort();
        opened.resolve();
      },
    };
    this.#entries.set(id, entry);
    if (target) release = subscribeDaemonStatus(bridge, report);
  }

  #report(entry: Entry, status: MainProcessState): void {
    const { bridge } = entry;
    if (status.connection.kind === "connecting" && !entry.connected) return;
    entry.open();
    const connected = status.connection.kind === "connected";
    if (connected !== entry.connected) {
      entry.connected = connected;
      this.sessionOwners.connectionsChanged();
    }
    const behind = status.remote?.state === "machineBehind";
    if (!entry.connected) {
      entry.projectionRelease?.();
      entry.projectionRelease = undefined;
      if (entry.projection.failure || entry.projection.source.machineBehind) {
        entry.projection = {
          ...entry.projection,
          source: { ...entry.projection.source, machineBehind: false },
          failure: undefined,
        };
        this.#publish();
      }
    } else
      entry.projectionRelease ??= followProjection(bridge, (current) => {
        if (current.phase === "reading") return;
        entry.projection = {
          source: { ...entry.projection.source, machineBehind: behind && current.phase === "read" },
          last: current.phase === "read" ? current.summary : entry.projection.last,
          failure: current.phase === "failed" ? current : undefined,
        };
        this.#publish();
      });
  }

  #reset(): void {
    const { localId } = this.#reading;
    for (const [id, entry] of this.#entries) {
      if (id !== localId) this.#remove(id, entry);
      else entry.projection = { ...entry.projection, source: { machineId: id } };
    }
    if (!this.#reading.machines.length) return;
    this.#reading = { localId, machines: [] };
    this.#publish();
    this.#changes.emit();
  }

  #remove(id: MachineId, entry: Entry): void {
    this.#entries.delete(id);
    entry.close();
    this.sessionOwners.connectionsChanged();
  }
  #clear(): void {
    for (const [id, entry] of this.#entries) this.#remove(id, entry);
    this.#bell = { phase: "reading" };
  }
  #publish(): void {
    this.#bell = combinedBell(Array.from(this.#entries.values(), (entry) => entry.projection));
    this.#projections.emit();
  }
}

interface DirectoryReading {
  readonly localId: MachineId | undefined;
  readonly machines: readonly MachineEntry[];
}

interface Entry {
  readonly bridge: PlatformBridge;
  readonly machine: Pick<PlatformBridge, "daemon" | "transportReconnect"> & {
    readonly machineId: MachineId;
  };
  readonly opened: Promise<void>;
  readonly replacement: string | undefined;
  readonly activeSelection: (() => MachineConnectionSubscribeRequest | undefined) | undefined;
  readonly follow: ((selection: MachineConnectionSubscribeRequest) => void) | undefined;
  connected: boolean;
  report(status: MainProcessState): void;
  open(): void;
  projectionRelease: (() => void) | undefined;
  projection: MachineReading;
  close(): void;
}
