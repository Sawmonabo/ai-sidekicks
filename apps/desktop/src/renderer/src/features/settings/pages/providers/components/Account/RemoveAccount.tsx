import { useState, type ReactNode } from "react";
import { PROVIDER_ACCOUNT_IN_USE_CODE } from "@ai-sidekicks/contracts/provider/account/methods";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";

/** Remove the selected account from the registry only after confirming what it forgets. */
export function RemoveAccount({
  account,
  onRemoved,
}: {
  readonly account: ListedProviderAccount;
  readonly onRemoved: () => void;
}): ReactNode {
  const bridge = usePlatformBridge();
  const [confirming, setConfirming] = useState(false);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<ExtendedRefusal>();
  async function remove(): Promise<void> {
    setBusy(true);
    setFailure(undefined);
    const reply = await callDaemon(bridge, "provider.account.delete", {
      accountId: account.accountId,
    });
    setBusy(false);
    if (reply.status === "refused") setFailure(reply.refusal);
    else onRemoved();
  }
  if (!confirming)
    return (
      <button className="meridian-clickable-word" type="button" onClick={() => setConfirming(true)}>
        Remove
      </button>
    );
  return (
    <div className="meridian-settings-page__state">
      <p>
        Remove {account.observedAccountEmail ?? account.label} from this list? Its{" "}
        {(account.homePlaces?.length ?? 0) > 1 ? "folders are" : "folder is"} left untouched.
        Sign-in history and spend go with it.
      </p>
      <div className="meridian-settings-page__actions">
        <button
          type="button"
          className="meridian-settings-page__action meridian-action-button"
          disabled={busy}
          onClick={() => {
            setConfirming(false);
            setFailure(undefined);
          }}
        >
          Cancel
        </button>
        <button
          type="button"
          className="meridian-settings-page__action meridian-settings-page__action--destructive meridian-action-button"
          disabled={busy}
          onClick={() => {
            void remove();
          }}
        >
          Remove
        </button>
      </div>
      {failure !== undefined && <RemovalFailure refusal={failure} />}
    </div>
  );
}

function RemovalFailure({ refusal }: { readonly refusal: ExtendedRefusal }): ReactNode {
  const bridge = usePlatformBridge();
  const sessions =
    refusal.accountHolders?.heldBy === "sessions" ? refusal.accountHolders.sessionIds : [];
  const directory = useSessionDirectory(sessionDirectoryFeedFor(bridge), sessions.length > 0);
  const names = sessions.flatMap((id) => {
    const session = listedSessionOf(directory, id);
    return session ? [sessionDisplayTitleOf(session).text] : [];
  });
  const detail =
    refusal.code !== PROVIDER_ACCOUNT_IN_USE_CODE
      ? refusedActWords("remove the account", refusal)
      : refusal.accountHolders?.heldBy === "waitingSteps"
        ? "A workflow is waiting on this account. Stop it first."
        : "A session is running on this account. Stop it first.";
  return (
    <InlineRefusal
      code={refusal.code}
      attempt={refusal}
      detail={names.length === 0 ? detail : `${detail} ${names.join(", ")}`}
      isQuiet
    />
  );
}
