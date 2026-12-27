import type { AgentChildRunStopAllResponse } from "@ai-sidekicks/contracts/run/children";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { quantity } from "#renderer/lib/wire/figures.js";
import type { Announce } from "#renderer/components/LiveAnnouncer/announcer.js";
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
  readonly summary?: string;
  readonly turn?: string;
}

class SessionStops {
  readonly #changes = new Emitter<void>("session stops");
  #reading: StopReading = { busy: false };

  public snapshot = (): StopReading => this.#reading;
  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);

  public dismiss = (): void => {
    if (this.#reading.busy) return;
    this.#reading = { busy: false };
    this.#changes.emit();
  };

  public async stop(
    dispatch: () => Promise<AgentChildRunStopAllResponse>,
    announce: Announce,
    turn?: string,
  ): Promise<void> {
    if (this.#reading.busy) return;
    this.#reading = { busy: true };
    this.#changes.emit();
    let next: StopReading = { busy: false };
    try {
      const response = await dispatch();
      const failures = new Set(
        response.children
          .filter((outcome) => outcome.outcome === "failed")
          .map(({ child }) => (child.kind === "agent" ? child.agentId : child.childHandle)),
      ).size;
      const words: string[] = [];
      if (failures > 0) words.push(`Couldn't stop ${quantity(failures, "sidekick")}`);
      switch (response.childrenFailure) {
        case "targetsChanged":
          words.push("Couldn't stop · Sidekicks changed");
          break;
        case "unavailable":
          words.push("Couldn't stop sidekicks");
          break;
        case "recordingFailed":
          words.push("Couldn't save stop results");
          break;
      }
      next = {
        busy: false,
        response,
        ...(words.length > 0 && { summary: words.join(" · ") }),
        ...(turn !== undefined && { turn }),
      };
      // Rows can be folded, or the pane closed. Speak once in the initiating window.
      if (next.summary) announce(next.summary, "assertive");
    } catch (error) {
      // Interrupt everything has its own command and turn feedback.
      if (turn !== undefined || !(error instanceof RefusalError)) throw error;
      const summary = refusedActWords("stop", error.refusal);
      next = { busy: false, summary };
      announce(summary, "assertive");
    } finally {
      this.#reading = next;
      this.#changes.emit();
    }
  }
}
