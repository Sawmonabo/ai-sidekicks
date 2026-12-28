import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { LatestFeed } from "#renderer/store/shared-feed.js";

/** Share one address check across visible labels. Navigation always resolves afresh. */
export class SessionOwners {
  readonly #directory: SessionLocator;
  readonly #readings = new Map<SessionId, LatestFeed<MachineId | undefined>>();

  public constructor(directory: SessionLocator) {
    this.#directory = directory;
  }

  public snapshot(id: SessionId): MachineId | undefined {
    return this.#readings.get(id)?.state;
  }

  public watch(id: SessionId, notify: () => void): () => void {
    const reading =
      this.#readings.get(id) ??
      new LatestFeed<MachineId | undefined>((publish) => {
        const request = new AbortController();
        const { signal } = request;
        publish(undefined);
        // Finish replacing the directory's connections before asking the surviving ones.
        queueMicrotask(() => {
          if (signal.aborted) return;
          // A failed check leaves the generic action. Opening reports any failure.
          void this.#directory
            .locate(id, signal)
            .catch(() => undefined)
            .then((owner) => {
              if (!signal.aborted) publish(owner);
            });
        });
        return () => request.abort();
      });
    this.#readings.set(id, reading);
    const release = reading.watch(notify);
    return () => {
      release();
      if (!reading.hasReaders && this.#readings.get(id) === reading) this.#readings.delete(id);
    };
  }

  /** Forget the previous answer immediately, including during a new handshake. */
  public connectionsChanged(): void {
    for (const reading of this.#readings.values()) reading.reread();
  }
}

interface SessionLocator {
  locate(id: SessionId, signal: AbortSignal): Promise<MachineId | undefined>;
}
