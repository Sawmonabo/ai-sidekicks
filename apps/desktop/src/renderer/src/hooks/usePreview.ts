import { useSyncExternalStore } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { followPreview, type PreviewReading } from "#renderer/services/daemon/session/preview.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import { Emitter } from "#renderer/lib/emitter.js";

const HELD_PREVIEW = new HeldValueKey<PreviewFeed>();
const WAITING: PreviewReading = {};

/** One shared pair of subscriptions while the header or pane is mounted over this session. */
export function usePreview(
  bridge: PlatformBridge,
  session: SessionStore | undefined,
): PreviewReading {
  const source = session?.heldValues.valueOf(HELD_PREVIEW, () => new PreviewFeed(bridge, session));
  return useSyncExternalStore(source?.subscribe ?? idle, source?.read ?? waiting);
}

class PreviewFeed {
  readonly #changes = new Emitter<void>("preview");
  #reading = WAITING;
  #subscribers = 0;
  #stop: (() => void) | undefined;
  readonly #open: () => () => void;
  public readonly read = (): PreviewReading => this.#reading;
  public readonly subscribe = (listener: () => void): (() => void) => {
    const release = this.#changes.subscribe(listener);
    if (++this.#subscribers === 1) this.#stop = this.#open();
    return () => {
      release();
      if (--this.#subscribers === 0) {
        this.#stop?.();
        this.#stop = undefined;
        this.#reading = WAITING;
      }
    };
  };
  public constructor(bridge: PlatformBridge, session: SessionStore) {
    this.#open = () =>
      followPreview(bridge, session.sessionId as SessionId, (reading) => {
        this.#reading = { ...this.#reading, ...reading };
        this.#changes.emit();
      });
  }
}

function idle(): () => void {
  return () => undefined;
}
function waiting(): PreviewReading {
  return WAITING;
}
