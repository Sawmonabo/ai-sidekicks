// The bell already owns the whole subscription. Share it with the desktop's
// background reader without a second open, including across overlapping windows.
import type { AttentionProjection } from "@ai-sidekicks/contracts/attention";
import type { DeviceListReading } from "@ai-sidekicks/contracts/device";
import type { MachineConnectionSubscribeRequest } from "@ai-sidekicks/contracts/machine/connection";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import { ATTENTION_STREAM, CONTROL_PLANE_STREAM } from "#shared/daemon/streams.js";
import type { HeldStream } from "./channel.js";
import type { AttentionUpdate } from "./messages.js";

export class LinkedAttention {
  readonly #owners = new Map<MachineId, Map<HeldStream, Frame>>();
  readonly #publish: (update: AttentionUpdate) => void;

  public constructor(publish: (update: AttentionUpdate) => void) {
    this.#publish = publish;
  }

  /** Only the local service can supply account names. */
  public local(held: HeldStream, json: string): void {
    if (held.method !== CONTROL_PLANE_STREAM) return;
    const reading = JSON.parse(json) as DeviceListReading;
    if (reading.type === "unread" && reading.reason !== "signedOut") return;
    const machines =
      reading.type === "unread"
        ? []
        : reading.list.machines.filter((machine) => machine.remoteControl);
    this.#publish({
      kind: "devices",
      machines: machines.map(({ machineId, name }) => ({ machineId, name })),
    });
  }

  public receive(source: MachineConnectionSubscribeRequest, held: HeldStream, json: string): void {
    if (
      held.method !== ATTENTION_STREAM ||
      !held.params ||
      typeof held.params !== "object" ||
      Object.keys(held.params).length
    )
      return;
    const { machineId } = source;
    const entries = this.#owners.get(machineId) ?? new Map<HeldStream, Frame>();
    if (!entries.has(held)) {
      this.#owners.set(machineId, entries);
      held.lifetime.signal.addEventListener("abort", () => this.#remove(machineId, held), {
        once: true,
      });
    }
    const frame = {
      kind: "attention",
      source,
      projection: JSON.parse(json) as AttentionProjection,
    } as const;
    entries.set(held, frame);
    if (entries.values().next().value === frame) this.#publish(frame);
  }

  public release(source: MachineConnectionSubscribeRequest): void {
    const entries = this.#owners.get(source.machineId);
    if (!entries) return;
    for (const [held, frame] of entries)
      if (frame.source === source) this.#remove(source.machineId, held);
  }

  #remove(id: MachineId, held: HeldStream): void {
    const entries = this.#owners.get(id);
    const current = entries?.values().next().value;
    if (!entries || !current) return;
    const active = current === entries.get(held);
    entries.delete(held);
    if (!entries.size) this.#owners.delete(id);
    if (active) {
      this.#publish({ kind: "attention", source: current.source, projection: undefined });
      const next = entries.values().next().value;
      if (next) this.#publish(next);
    }
  }
}

type Frame = Extract<AttentionUpdate, { kind: "attention" }>;
