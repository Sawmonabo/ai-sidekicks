// One connection per permitted target. Selecting a computer attaches a
// window to its existing wire. It never replaces a background connection.
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import { validateSessionId } from "@ai-sidekicks/contracts/session/id";
import { Emitter } from "#renderer/lib/emitter.js";
import {
  combinedBell,
  type BellReading,
  type MachineBell,
  type MachineReading,
} from "#renderer/store/attention/bell.js";
import { subscribeDaemonStatus } from "../../daemon/status.js";
import type { WebAccount } from "../account.js";
import { WebMachine } from "../channel.js";
import type { WebNotifications } from "../notifications.js";
import { WebPresence } from "./presence.js";

export class LinkedMachines implements MachineBell {
  readonly #account: WebAccount;
  readonly #notifications: WebNotifications;
  readonly #entries = new Map<MachineId, Entry>();
  readonly #changes = new Emitter<void>("notifications across machines");
  #reading: BellReading = { phase: "reading" };
  readonly subscribe = (changed: () => void): (() => void) => this.#changes.subscribe(changed);
  readonly snapshot = (): BellReading => this.#reading;

  constructor(account: WebAccount, notifications: WebNotifications) {
    this.#account = account;
    this.#notifications = notifications;
    this.sync();
  }

  get(id: MachineId): WebMachine | undefined {
    return this.#entries.get(id)?.machine;
  }

  sync(): void {
    const { machines } = this.#account.snapshot();
    const enabled = new Set(
      machines.filter((item) => item.remoteControl).map((item) => item.machineId),
    );
    let changed = false;
    for (const [id, entry] of this.#entries) {
      if (enabled.has(id)) continue;
      this.#entries.delete(id);
      entry.close();
      changed = true;
    }
    for (const row of machines) {
      if (!row.remoteControl) continue;
      const id = row.machineId;
      const name = machines.length > 1 ? row.name : undefined;
      const current = this.#entries.get(id);
      if (current && current.projection.source.name === name) continue;
      const source = { machineId: id, ...(name !== undefined && { name }) };
      if (current) current.projection = { ...current.projection, source };
      else
        this.#entries.set(
          id,
          this.#start(new WebMachine(this.#account, id), {
            source,
            last: undefined,
            failure: undefined,
          }),
        );
      changed = true;
    }
    if (changed) this.#publish();
  }

  /** Wait only for initial handshakes. A parked or lost peer is not a reason
   * to start a new connection, or to ask the selected machine for its data. */
  async locate(id: string, signal: AbortSignal): Promise<MachineId | undefined> {
    if (!validateSessionId(id)) return;
    const found = Promise.withResolvers<Entry | undefined>();
    const scope = new AbortController();
    const active = AbortSignal.any([signal, scope.signal]);
    const answers = Array.from(this.#entries.values(), async (entry) => {
      const { machine } = entry;
      await entry.opened;
      if (active.aborted || !entry.connected) return;
      const generation = machine.transportReconnect.connection;
      const held = await machine.holdsSession(id, active);
      if (generation !== machine.transportReconnect.connection)
        throw new Error("Connection changed during lookup");
      if (held) found.resolve(entry);
    });
    // A positive answer need not wait for a slower machine. Only the
    // absence of any positive answer depends on every lookup finishing.
    void Promise.allSettled(answers).then((results) => {
      if (results.some((result) => result.status === "rejected"))
        found.reject(new Error("Session lookup failed"));
      else found.resolve(undefined);
    });
    const winner = await found.promise;
    scope.abort();
    signal.throwIfAborted();
    if (!winner) return;
    const { machine } = winner;
    if (
      winner.connected &&
      this.get(machine.machineId) === machine &&
      this.#account.links(machine.machineId)
    )
      return machine.machineId;
    throw new Error("Session owner disconnected");
  }

  close(): void {
    for (const entry of this.#entries.values()) entry.close();
    this.#entries.clear();
    this.#changes.clear();
  }

  #start(machine: WebMachine, projection: MachineReading): Entry {
    const opened = Promise.withResolvers<void>();
    const presence = new WebPresence(machine);
    const entry: Entry = {
      machine,
      projection,
      opened: opened.promise,
      connected: false,
      close: () => {
        machine.close();
        release();
        presence.close();
        this.#notifications.release(machine);
        opened.resolve();
      },
    };
    const release = subscribeDaemonStatus(machine, (report) => {
      presence.follow(report);
      if (report.connection.kind === "connecting") return;
      opened.resolve();
      const connected = report.connection.kind === "connected";
      if (connected === entry.connected) return;
      entry.connected = connected;
      if (connected)
        this.#notifications.connected(machine, (current) => {
          if (current.phase === "reading") return;
          entry.projection = {
            source: entry.projection.source,
            last: current.phase === "read" ? current.summary : entry.projection.last,
            failure: current.phase === "failed" && entry.connected ? current : undefined,
          };
          this.#publish();
        });
      else if (entry.projection.failure) {
        entry.projection = { ...entry.projection, failure: undefined };
        this.#publish();
      }
    });
    return entry;
  }

  #publish(): void {
    this.#reading = combinedBell(Array.from(this.#entries.values(), (entry) => entry.projection));
    this.#changes.emit();
  }
}

interface Entry {
  readonly machine: WebMachine;
  readonly opened: Promise<void>;
  connected: boolean;
  projection: MachineReading;
  close(): void;
}
