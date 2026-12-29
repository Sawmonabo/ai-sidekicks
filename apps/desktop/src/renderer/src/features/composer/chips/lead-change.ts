import {
  AGENT_PROVIDER_BINDING_CHANGED_EVENT,
  AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT,
} from "@ai-sidekicks/contracts/agent/provider-binding";
import {
  payloadOf,
  type ProjectedSessionEvent,
} from "#renderer/store/session/entities/vocabulary.js";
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

/** A first-request refusal can restore the previous payer without a second switch. */
export function leadBindingSequence(
  standing: readonly ProjectedSessionEvent[],
  agentId: string | undefined,
): number | undefined {
  return standing.findLast((event) => {
    const change =
      payloadOf(event, AGENT_PROVIDER_BINDING_CHANGED_EVENT) ??
      payloadOf(event, AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT);
    return change !== undefined && change.agentId === agentId;
  })?.sequence;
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
