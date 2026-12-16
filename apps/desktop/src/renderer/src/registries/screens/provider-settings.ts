import type { ProviderPlaceRequest } from "@ai-sidekicks/contracts/provider/settings";
import type { ProviderAccountId } from "@ai-sidekicks/contracts/provider/account/record";
import { settingsRoute } from "#renderer/routing/readers.js";
import type { WindowStore } from "#renderer/store/window/store.js";

interface PendingRequest<Target> {
  readonly target: Target;
  readonly release: () => void;
}

/** A link to the page carries no pending selection or sign-in. */
class ProviderSettingsRequests<Target> {
  readonly #requests = new WeakMap<Window, PendingRequest<Target>>();

  open(owner: Window, frame: WindowStore, target: Target): void {
    this.take(owner);
    const destination = settingsRoute("providers", undefined);
    const release = frame.readable.subscribe((state, previous) => {
      if (state.route !== previous.route && state.route !== destination) this.take(owner);
    });
    this.#requests.set(owner, { target, release });
    frame.navigate(destination);
  }

  take(owner: Window): Target | undefined {
    const pending = this.#requests.get(owner);
    if (!pending) return undefined;
    pending.release();
    this.#requests.delete(owner);
    return pending.target;
  }
}

/** One explicit account renewal press awaiting its window's Providers page. */
export const signInRequests: ProviderSettingsRequests<ProviderAccountId> =
  new ProviderSettingsRequests();

/** One command row a session's missing-provider action asks the Providers page to reveal. */
export const commandRequests: ProviderSettingsRequests<ProviderPlaceRequest> =
  new ProviderSettingsRequests();
