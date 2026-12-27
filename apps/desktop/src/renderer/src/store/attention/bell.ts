// The bell alone combines machines. Session badges, seen writes and every
// other consumer continue to read their own machine's projection.
import type { AttentionItem } from "@ai-sidekicks/contracts/attention";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import { AttentionSummary, type AttentionReading } from "./summary.js";

export interface BellSource {
  readonly machineId: MachineId;
  readonly name?: string;
  /** A current desktop handshake says this source needs a newer service. */
  readonly machineBehind?: boolean;
}

export interface MachineReading {
  readonly source: BellSource;
  readonly last: AttentionSummary | undefined;
  readonly failure: Extract<AttentionReading, { phase: "failed" }> | undefined;
}

export type BellReading =
  | Exclude<AttentionReading, { phase: "read" }>
  | {
      readonly phase: "read";
      readonly summary: AttentionSummary;
      /** Present on a single projection only. Merged rows are never proof of a live stream. */
      readonly isCurrent?: () => boolean;
      readonly sources?: ReadonlyMap<AttentionItem, BellSource>;
      readonly failures?: readonly MachineReading[];
    };

export interface MachineBell {
  subscribe(changed: () => void): () => void;
  snapshot(): BellReading;
}

/** Keep the entry and its ids intact. Two machines can report identically
 * named sessions and even the same provider update. Neither replaces the other. */
export function combinedBell(machines: readonly MachineReading[]): BellReading {
  const sources = new Map<AttentionItem, BellSource>();
  const failures = machines.filter((machine) => machine.failure !== undefined);
  let ready = false;
  for (const { source, last } of machines) {
    if (!last) continue;
    ready = true;
    for (const item of last.liveItems) sources.set(item, source);
  }
  if (!ready && !failures.length) return { phase: "reading" };
  return { phase: "read", summary: new AttentionSummary([...sources.keys()]), sources, failures };
}
