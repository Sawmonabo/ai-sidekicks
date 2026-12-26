import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { accountControls } from "../../targets.js";
import { useState, type ReactNode } from "react";
import {
  PROVIDER_ACCOUNT_CREDENTIAL_DESTROY_REFUSED_CODE,
  PROVIDER_ACCOUNT_IN_USE_CODE,
} from "@ai-sidekicks/contracts/provider/account/methods";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";

/** Remove this account from the registry only after confirming what it forgets. */
export function RemoveAccount({
  account,
  pending,
  refusal,
  onCancel,
  onConfirm,
}: {
  readonly account: ListedProviderAccount;
  readonly pending: boolean;
  readonly refusal: ExtendedRefusal | undefined;
  readonly onCancel: () => void;
  readonly onConfirm: () => void;
}): ReactNode {
  const control = accountControls(account.accountId).remove;
  const [confirming, setConfirming] = useState(false);
  if (!confirming)
    return (
      <button
        {...settingsControlAnchor(control)}
        className="meridian-clickable-word"
        type="button"
        onClick={() => setConfirming(true)}
      >
        {control.label}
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
          disabled={pending}
          onClick={() => {
            setConfirming(false);
            onCancel();
          }}
        >
          Cancel
        </button>
        <button
          type="button"
          className="meridian-settings-page__action meridian-settings-page__action--destructive meridian-action-button"
          disabled={pending}
          onClick={onConfirm}
        >
          Remove
        </button>
      </div>
      {refusal !== undefined && <RemovalFailure refusal={refusal} />}
    </div>
  );
}

/** The account has left the registry, but the service still has cleanup to do. */
export function RemovedAccountFailure({
  label,
  refusal,
  onDismiss,
}: {
  readonly label: string;
  readonly refusal: ExtendedRefusal;
  readonly onDismiss: () => void;
}): ReactNode {
  const reason =
    refusal.code !== PROVIDER_ACCOUNT_CREDENTIAL_DESTROY_REFUSED_CODE
      ? "The background service couldn't finish cleanup."
      : refusal.cause === "locked"
        ? "Unlock the keychain so the background service can clear the saved credential."
        : "The saved credential couldn't be cleared. See Settings › Runtime.";
  return (
    <InlineRefusal
      isQuiet
      code={refusal.code}
      detail={`${label} was removed. ${reason}`}
      attempt={refusal}
      action={
        <button type="button" className="meridian-clickable-word" onClick={onDismiss}>
          Dismiss
        </button>
      }
    />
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
