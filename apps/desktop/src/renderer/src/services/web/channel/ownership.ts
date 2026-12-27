import { RelayError } from "@ai-sidekicks/channel/relay/websocket";
import { HANDSHAKE_DEADLINE_MS } from "@ai-sidekicks/contracts/jsonrpc/negotiation";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import type { DeviceId } from "@ai-sidekicks/contracts/trust-statement";
import { relayDisplaced } from "../account/identity.js";

/** Elect one tab per destination. Connect here can preempt the election, but the
 * actual connection stays locked until the previous owner has shut it down. */
export async function ownMachine(
  device: DeviceId,
  machine: MachineId,
  signal: AbortSignal,
  take: boolean,
  waiting: () => void,
  run: () => Promise<void>,
): Promise<void> {
  const name = `sidekicks-machine:${JSON.stringify([device, machine])}`;
  const election = `${name}:owner`;
  const open = async (): Promise<void> => {
    signal.throwIfAborted();
    // A suspended previous tab must not hold an explicit transfer open indefinitely.
    const transfer = take
      ? AbortSignal.any([signal, AbortSignal.timeout(HANDSHAKE_DEADLINE_MS)])
      : signal;
    await navigator.locks.request(name, { signal: transfer }, async () => {
      // An aborted database transaction is not an election loss.
      const displaced = await relayDisplaced(
        device,
        machine,
        signal,
        take ? "resume" : "check",
      ).catch((cause: unknown) => {
        throw new Error("Could not read the browser connection state", { cause });
      });
      if (displaced) throw new RelayError("displaced");
      signal.throwIfAborted();
      await run();
    });
  };
  if (take) {
    await navigator.locks.request(election, { steal: true }, open);
    return;
  }
  await navigator.locks.request(election, { ifAvailable: true }, async (lock) => {
    if (signal.aborted) return;
    if (lock) return open();
    waiting();
    // Closing or crashing releases the lock. No heartbeat or polling is needed.
    await navigator.locks.request(election, { signal }, open);
  });
}
