import type { AgentChildRunStopAllResponse } from "@ai-sidekicks/contracts/run/children";
import { Emitter } from "#renderer/lib/emitter.js";
import { HeldValueKey } from "./held-values.js";
import type { SessionStore } from "./store.js";

const STOPS = new HeldValueKey<SessionStops>();

/** The pane and working line share one stop and its per-child answers for this session. */
export function stopsFor(session: SessionStore): SessionStops {
  return session.heldValues.valueOf(STOPS, () => new SessionStops());
}

interface StopReading {
  readonly busy: boolean;
  readonly response?: AgentChildRunStopAllResponse;
}

class SessionStops {
  readonly #changes = new Emitter<void>("session stops");
  #reading: StopReading = { busy: false };

  public snapshot = (): StopReading => this.#reading;
  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);

  public async stop(dispatch: () => Promise<AgentChildRunStopAllResponse>): Promise<void> {
    if (this.#reading.busy) return;
    this.#reading = { busy: true };
    this.#changes.emit();
    let response: AgentChildRunStopAllResponse | undefined;
    try {
      response = await dispatch();
    } finally {
      this.#reading = response === undefined ? { busy: false } : { busy: false, response };
      this.#changes.emit();
    }
  }
}
