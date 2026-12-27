import { type ReactNode, useSyncExternalStore } from "react";
import { formatWireString } from "#renderer/lib/wire/figures.js";
import type { WebAccount } from "#renderer/services/web/account.js";

/** Signing out must remain possible with no reachable computer or platform bridge. */
export function WebDevices({ account }: { readonly account: WebAccount }): ReactNode {
  const {
    account: { displayName },
  } = useSyncExternalStore(account.subscribe, account.snapshot);
  return (
    <div className="meridian-settings-page__actions">
      <span>
        Signed in as <bdi>{formatWireString(displayName)}</bdi>
      </span>
      <button
        className="meridian-action-button"
        type="button"
        onClick={() => void account.signOut()}
      >
        Sign out
      </button>
    </div>
  );
}
