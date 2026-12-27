import { refusedActWords } from "#renderer/lib/code-words.js";
import { Emitter } from "#renderer/lib/emitter.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** Shared progress and any refusal for the active lead's controls. */
export interface LeadChangeReading {
  readonly isWriting: boolean;
  readonly refusal?: ExtendedRefusal;
}

const CHANGE = new HeldValueKey<LeadChange>();

/** Sends and lead controls in every view of the same session share one pending write. */
export function leadChangeFor(session: SessionStore): LeadChange {
  return session.heldValues.valueOf(CHANGE, () => new LeadChange());
}

class LeadChange {
  readonly #changes = new Emitter<void>("session lead change");
  #reading: LeadChangeReading = { isWriting: false };

  public snapshot = (): LeadChangeReading => this.#reading;
  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);

  /** Claim the write before dispatch so an immediate send cannot overtake it. */
  public async write(act: string, dispatch: () => Promise<DaemonReply<unknown>>): Promise<boolean> {
    if (this.#reading.isWriting) {
      return false;
    }
    this.#publish({ isWriting: true });
    const result = await dispatch();
    if (result.status === "refused") {
      const refusal = result.refusal;
      this.#publish({
        isWriting: false,
        refusal: { ...refusal, detail: refusedActWords(act, refusal) },
      });
    } else {
      this.#publish({ isWriting: false });
    }
    return result.status === "served";
  }

  #publish(reading: LeadChangeReading): void {
    this.#reading = reading;
    this.#changes.emit();
  }
}
