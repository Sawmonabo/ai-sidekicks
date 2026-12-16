import type { ProviderAccountId } from "@ai-sidekicks/contracts/provider/account/record";
import { settingsRoute } from "#renderer/routing/readers.js";
import type { WindowStore } from "#renderer/store/window/store.js";

interface PendingSignIn {
  readonly account: ProviderAccountId;
  readonly release: () => void;
}

/** Only a press can hand off a sign-in. A link to the page never starts one. */
class SignInRequests {
  readonly #requests = new WeakMap<Window, PendingSignIn>();

  open(owner: Window, frame: WindowStore, account: ProviderAccountId): void {
    this.take(owner);
    const destination = settingsRoute("providers", undefined);
    const release = frame.readable.subscribe((state, previous) => {
      if (state.route !== previous.route && state.route !== destination) this.take(owner);
    });
    this.#requests.set(owner, { account, release });
    frame.navigate(destination);
  }

  take(owner: Window): ProviderAccountId | undefined {
    const pending = this.#requests.get(owner);
    if (!pending) return undefined;
    pending.release();
    this.#requests.delete(owner);
    return pending.account;
  }
}

/** One explicit account renewal press awaiting its window's Providers page. */
export const signInRequests: SignInRequests = new SignInRequests();
