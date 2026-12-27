import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import {
  followProviderCommands,
  type ProviderCommandReadState,
} from "#renderer/services/daemon/session/provider-commands.js";

/** A switch of provider or session releases the old subscription first. */
export interface ProviderCommandReadKey {
  readonly bridge: PlatformBridge;
  readonly sessionId: string;
  readonly providerName: ProviderId | undefined;
  readonly providerAccountId?: string | undefined;
}

const NOT_CHECKED: ProviderCommandReadState = { phase: "not-checked" };

/** One live inventory shared by completion and the decision to run or forward a typed word. */
export class ProviderCommandEnumeration {
  #state: ProviderCommandReadState = NOT_CHECKED;
  #key: ProviderCommandReadKey | undefined;
  #release: (() => void) | undefined;
  readonly #listeners = new Set<() => void>();

  /** The session's latest complete frame. */
  public snapshot = (): ProviderCommandReadState => this.#state;

  /** Watch the current inventory. */
  public subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => {
      this.#listeners.delete(listener);
    };
  };

  /** A single session stream serves repeated edits to this line. */
  public open(key: ProviderCommandReadKey): void {
    if (
      this.#key?.bridge === key.bridge &&
      this.#key.sessionId === key.sessionId &&
      this.#key.providerName === key.providerName &&
      this.#key.providerAccountId === key.providerAccountId
    )
      return;
    this.#release?.();
    this.#key = key;
    this.#publish({ phase: "not-loaded" });
    this.#release = followProviderCommands(key.bridge, key.sessionId, (state) => {
      if (this.#key !== key) return;
      if (
        state.phase === "served" &&
        state.list.commands.some(
          ({ binding }) =>
            (key.providerName !== undefined && key.providerName !== binding.providerName) ||
            (key.providerAccountId !== undefined &&
              key.providerAccountId !== binding.providerAccountId),
        )
      ) {
        this.#publish({ phase: "not-loaded" });
        return;
      }
      this.#publish(state);
    });
  }

  /** Release the stream when nothing is being completed. */
  public close(): void {
    if (this.#key === undefined) return;
    this.#key = undefined;
    this.#release?.();
    this.#release = undefined;
    this.#publish(NOT_CHECKED);
  }

  #publish(state: ProviderCommandReadState): void {
    this.#state = state;
    for (const listener of this.#listeners) listener();
  }
}
