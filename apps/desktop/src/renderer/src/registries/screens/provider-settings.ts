import type { ProviderAccountId } from "@ai-sidekicks/contracts/provider/account/record";
import { renewalControlId, settingsRoute } from "#renderer/routing/readers.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import type { WindowStore } from "#renderer/store/window/store.js";

// A missing session can return the window to the very same route object. Retire an
// unconsumed request on departure even if the account read has not yet answered.
class ProviderSignInRequests {
  readonly #requests = new WeakMap<
    AppRoute,
    { accountId: ProviderAccountId; release?: () => void }
  >();

  open(frame: WindowStore, accountId: ProviderAccountId): void {
    const destination = settingsRoute("providers", renewalControlId(accountId));
    this.#requests.set(destination, { accountId });
    frame.navigate(destination, {
      afterCommit: (owner) => {
        const request = this.#requests.get(destination);
        if (!request) return;
        if (owner.getState().route !== destination) {
          this.#requests.delete(destination);
          return;
        }
        request.release = owner.readable.subscribe(({ route }) => {
          if (route !== destination) this.take(destination);
        });
      },
      afterCancel: () => {
        this.#requests.delete(destination);
      },
    });
  }

  take(route: AppRoute): ProviderAccountId | undefined {
    const request = this.#requests.get(route);
    request?.release?.();
    this.#requests.delete(route);
    return request?.accountId;
  }
}

/** One explicit account renewal per press, consumed by the destination window. */
export const signInRequests: ProviderSignInRequests = new ProviderSignInRequests();
