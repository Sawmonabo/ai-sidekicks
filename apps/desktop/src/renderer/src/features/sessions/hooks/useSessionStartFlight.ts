import { useSyncExternalStore } from "react";

import { Emitter } from "#renderer/lib/emitter.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { HeldValueKey, type HeldValues } from "#renderer/store/session/held-values.js";

/** The admission check runs in the handler's own tick, before a second press can reach it. */
export interface SessionStartFlight extends StartSnapshot {
  readonly admit: () => boolean;
  readonly settle: (refusal?: ExtendedRefusal) => void;
}

/** Follow one draft's create through navigation away from the draft and back again. */
export function useSessionStartFlight(held: HeldValues): SessionStartFlight {
  const flight = held.valueOf(START_FLIGHT, () => new StartFlight());
  const snapshot = useSyncExternalStore(flight.subscribe, flight.read);
  return { ...snapshot, admit: flight.admit, settle: flight.settle };
}

interface StartSnapshot {
  readonly hasStarted: boolean;
  readonly isOutstanding: boolean;
  readonly refusal: ExtendedRefusal | undefined;
}

const START_FLIGHT = new HeldValueKey<StartFlight>();

class StartFlight {
  readonly #changes = new Emitter<void>("session start");
  #snapshot: StartSnapshot = { hasStarted: false, isOutstanding: false, refusal: undefined };

  public readonly subscribe = (notify: () => void): (() => void) => this.#changes.subscribe(notify);

  public readonly read = (): StartSnapshot => this.#snapshot;

  public readonly admit = (): boolean => {
    if (this.#snapshot.isOutstanding) {
      return false;
    }
    this.#snapshot = { hasStarted: true, isOutstanding: true, refusal: undefined };
    this.#changes.emit();
    return true;
  };

  public readonly settle = (refusal?: ExtendedRefusal): void => {
    this.#snapshot = { hasStarted: true, isOutstanding: false, refusal };
    this.#changes.emit();
  };
}
