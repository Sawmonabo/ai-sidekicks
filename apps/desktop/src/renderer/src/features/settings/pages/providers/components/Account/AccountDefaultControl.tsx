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
  if (account.isDefault) {
    return null;
  }
  const isThisAccount = move.kind !== "idle" && move.accountId === account.accountId;
  return (
    <div className="meridian-settings-page__state">
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={isThisAccount && move.kind === "moving"}
        onClick={onSetAsDefault}
      >
        Set as default
      </button>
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
