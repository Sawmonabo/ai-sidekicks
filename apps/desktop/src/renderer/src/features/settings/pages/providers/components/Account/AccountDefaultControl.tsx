import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { accountControls } from "../../targets.js";
import type { ProviderAccount } from "@ai-sidekicks/contracts/provider/account/record";
import type { ReactNode } from "react";

import { readCarriedLoginRemedy } from "#renderer/services/provider-accounts/refusal-details.js";
import { AccountPlaneRefusal } from "../AccountPlaneRefusal.js";
import type { AccountDefaultMove } from "../../hooks/useAccountDefaultMove.js";

/** A refused move stays on the account whose default control was pressed. */
export function AccountDefaultControl(props: {
  readonly account: ProviderAccount;
  readonly move: AccountDefaultMove;
  readonly onSetAsDefault: () => void;
}): ReactNode {
  const { account, move, onSetAsDefault } = props;
  const control = accountControls(account.accountId).makeDefault;
  const isThisAccount = move.kind !== "idle" && move.accountId === account.accountId;
  // A press on the row can still fail when the visible mark is already here.
  if (account.isDefault && !(isThisAccount && move.kind === "refused")) return null;
  return (
    <div className="meridian-settings-page__state">
      {!account.isDefault && (
        <button
          {...settingsControlAnchor(control)}
          type="button"
          className="meridian-clickable-word"
          disabled={isThisAccount && move.kind === "moving"}
          onClick={onSetAsDefault}
        >
          {control.label}
        </button>
      )}
      {isThisAccount && move.kind === "refused" ? (
        // No live role: the refusal announces itself through the app's announcer.
        <div className="meridian-settings-page__state meridian-settings-page__state--failed">
          <AccountPlaneRefusal
            refusal={move.refusal}
            provider={account.provider}
            carriedRemedy={readCarriedLoginRemedy(move.refusal)}
            currentSection="providers"
          />
        </div>
      ) : null}
    </div>
  );
}
