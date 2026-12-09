// One session's context reading as the composer last heard it, from which `/compact` learns when
// its compaction started. The follow that feeds it is `hooks/useFollowedSessionContext.ts`'s, so a
// holder a discarded render made owns no stream.

import type { SessionContextReading } from "@ai-sidekicks/contracts/session/inspector";

import type { Unsubscribe } from "#shared/preload-api.js";
import { Emitter } from "#renderer/lib/emitter.js";
import type { SessionContextFrame } from "#renderer/services/daemon/session/context-reading.js";

/** A wait for the session's next compaction to start, and the way to stop waiting. */
export interface CompactionStartWait {
  /** Settles once a compaction starts after the wait began; never rejects. */
  readonly started: Promise<void>;
  /** Stop listening; `started` then never settles. */
  readonly stop: Unsubscribe;
}

/** The newest context reading of one session, and word of each new one. */
export class FollowedSessionContext {
  readonly #changes = new Emitter<void>("session context reading");
  #reading: SessionContextReading | undefined = undefined;

  /** Take one frame of the follow; a lost stream leaves no reading known. */
  public take = (frame: SessionContextFrame): void => {
    this.#reading = frame.kind === "read" ? frame.reading : undefined;
    this.#changes.emit();
  };

  /**
   * Wait for a compaction to start: a reading that is compacting right after a known one that was
   * not, with no loss between; the reading standing when the wait begins counts as the one before.
   * No reading yet, or none since a loss, never counts as not compacting, so a compaction already
   * running, or one heard only once the stream came back, is not mistaken for the one asked for.
   */
  public waitForCompactionStart(): CompactionStartWait {
    let wasKnownIdle = this.#reading?.isCompacting === false;
    let stop: Unsubscribe = () => undefined;
    const started = new Promise<void>((resolve) => {
      stop = this.#changes.subscribe(() => {
        if (wasKnownIdle && this.#reading?.isCompacting === true) {
          stop();
          resolve();
        }
        wasKnownIdle = this.#reading?.isCompacting === false;
      });
    });
    return { started, stop };
  }
}
